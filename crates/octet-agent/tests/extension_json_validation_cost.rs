//! Heap cost of validating large extension messages, counted in code.
//!
//! Complexity. Validation of a value with n nodes and total size S must take O(n)
//! time and O(depth) extra space. The earlier check rebuilt the value as a sorted
//! deep copy (O(S) space, an O(k log k) `BTreeMap` per k-key object) and threw it
//! away, once per JSON-RPC envelope, again per parsed record and again per
//! `json` field. This binary counts heap bytes and allocations directly with a
//! counting allocator, so the numbers are deterministic and need no stopwatch.
//! It holds one test, because the counters are process-wide.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{json, Value};

struct Counting;
static ON: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ON.load(Ordering::Relaxed) {
            BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ON.load(Ordering::Relaxed) && new_size > layout.size() {
            BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new_size)
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Heap bytes and allocations made by `work`, which must own its input already.
fn measure<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    BYTES.store(0, Ordering::SeqCst);
    CALLS.store(0, Ordering::SeqCst);
    ON.store(true, Ordering::SeqCst);
    let out = work();
    ON.store(false, Ordering::SeqCst);
    (
        out,
        BYTES.load(Ordering::SeqCst),
        CALLS.load(Ordering::SeqCst),
    )
}

/// A history-shaped value: `messages` objects with several keys and text.
fn history(messages: usize) -> Value {
    let rows: Vec<Value> = (0..messages)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": [{"type": "text", "text": format!("message {i} {}", "x".repeat(200))}],
                "usage": {"input": i, "output": i * 2, "cacheRead": 0, "cacheWrite": 0},
                "timestamp": 1_700_000_000_000_u64 + i as u64,
            })
        })
        .collect();
    json!({"system": "s", "messages": rows, "tools": []})
}

fn size(value: &Value) -> usize {
    serde_json::to_string(value).unwrap().len()
}

#[test]
fn large_extension_messages_validate_without_copying_the_value() {
    for messages in [1_000usize, 4_000] {
        let request = history(messages);
        let wire_bytes = size(&request);

        let envelope = json!({"jsonrpc": "2.0", "id": 1, "result": request.clone()});
        let (parsed, envelope_bytes, envelope_calls) =
            measure(move || octet_agent::extension_api_v03::parse_json_rpc_envelope(envelope));
        parsed.expect("a portable envelope parses");

        let params = json!({
            "stream_id": "provider-1-1", "provider_id": "p", "model_id": "m",
            "request": request.clone(),
        });
        let (parsed, stream_bytes, stream_calls) =
            measure(move || octet_agent::extension_api_v04::parse_provider_stream_request(params));
        parsed.expect("a portable stream request parses");

        println!(
            "MEASURE messages={messages} wire_bytes={wire_bytes} \
             envelope_heap_bytes={envelope_bytes} envelope_allocs={envelope_calls} \
             stream_request_heap_bytes={stream_bytes} stream_request_allocs={stream_calls}"
        );

        // Guards, not benchmarks. One typed copy of the value is the floor (about 5.7x the
        // wire bytes and 4 allocations per message here). The earlier discarded deep
        // copies measured 45.6x and 73 per message for an envelope and 32.3x and 50 per
        // message for a stream request, so any return of a whole-value copy fails this.
        for (heap, calls) in [
            (envelope_bytes, envelope_calls),
            (stream_bytes, stream_calls),
        ] {
            assert!(
                heap < 10 * wire_bytes,
                "{heap} heap bytes for {wire_bytes} wire bytes"
            );
            assert!(
                calls < 10 * messages,
                "{calls} allocations for {messages} messages"
            );
        }
    }
}
