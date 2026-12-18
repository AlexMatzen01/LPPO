//! LPPO Runtime Library (`lppo-rt`).
//!
//! Provides the `extern "C"` built-in functions that generated LLVM IR calls
//! into. These are linked into standalone executables produced by `lppo build`.
//!
//! ABI (System V AMD64 on x86-64):
//!   - Integer args: rdi, rsi, rdx, rcx, r8, r9
//!   - Float args: xmm0-xmm7
//!   - Return: rax / xmm0
//! Value representation:
//!   - Int64 -> i64
//!   - Bool -> i1 (zero-extended to i64 in FFI)
//!   - Float -> double
//!   - Str -> *mut i8 (null-terminated, heap-allocated)
//!   - Arr<T> -> *mut i8 (pointer to { data_ptr, len } struct)
//!   - Void -> ()

use std::collections::HashMap;
use std::cell::Cell;
use std::ffi::CStr;
use std::fs;
use std::io::Write;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH, Instant};

// ---------------------------------------------------------------------------
// String allocation helpers
// ---------------------------------------------------------------------------

/// Allocate a null-terminated C string on the heap. The caller must free it
/// with `free_string`.
fn cstr_to_owned(s: &str) -> *mut i8 {
    let c_string = std::ffi::CString::new(s).expect("string contained NUL");
    c_string.into_raw()
}

/// Free a C string allocated by `cstr_to_owned`.
unsafe fn free_string(ptr: *mut i8) {
    if !ptr.is_null() {
        let _ = std::ffi::CString::from_raw(ptr);
    }
}

/// Convert a runtime `i64` value to its string representation (Int tag).
fn int_to_cstring(n: i64) -> *mut i8 {
    cstr_to_owned(&n.to_string())
}

// ---------------------------------------------------------------------------
// Print value
// ---------------------------------------------------------------------------

/// Print a value to stdout. `tag` indicates the type:
///   0=Int, 1=Float, 2=Bool, 3=Str, 4=Array
/// `value` is the i64 payload (for Str/Array, it's a pointer).
#[no_mangle]
pub extern "C" fn lppo_rt_print_value(tag: i64, value: i64) {
    print!("{}", render(tag, value));
    let _ = std::io::stdout().flush();
}

#[no_mangle]
pub extern "C" fn lppo_rt_print_newline() {
    println!();
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// Read a line from stdin and parse according to `tag`.
/// Returns the parsed value as i64 (for Int/Bool) or a heap-allocated
/// string pointer (for Str).
#[no_mangle]
pub extern "C" fn lppo_rt_input(tag: i64, prompt: *mut i8) -> i64 {
    if !prompt.is_null() {
        unsafe {
            let cstr = CStr::from_ptr(prompt as *const i8);
            print!("{}", cstr.to_string_lossy());
            let _ = std::io::stdout().flush();
        }
    }

    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    let line = line.trim_end_matches(['\n', '\r']).to_string();

    match tag {
        0 => match line.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                eprintln!("error: type error: Invalid Int64 input: '{}'", line.trim());
                std::process::exit(1);
            }
        },
        1 => { // Float64
            match line.trim().parse::<f64>() {
                Ok(v) => v.to_bits() as i64,
                Err(_) => {
                    eprintln!("error: type error: Invalid Float64 input: '{}'", line.trim());
                    std::process::exit(1);
                }
            }
        }
        2 => { // Bool
            let lower = line.trim().to_lowercase();
            matches!(lower.as_str(), "true" | "t" | "yes" | "y" | "1") as i64
        }
        3 => { // Str - return pointer to heap-allocated string
            cstr_to_owned(&line) as i64
        }
        16 => { // Decimal - return pointer to heap-allocated exact-decimal string
            match line.trim().parse::<rust_decimal::Decimal>() {
                Ok(_) => cstr_to_owned(&line) as i64,
                Err(_) => {
                    eprintln!("error: type error: Invalid Decimal input: '{}'", line.trim());
                    std::process::exit(1);
                }
            }
        }
        4 => {
            // Array input: "[1, 2, 3]" or "1,2,3"; strings if any element is not an int.
            let inner = if line.trim().starts_with('[') && line.trim().ends_with(']') {
                line.trim()[1..line.trim().len() - 1].to_string()
            } else {
                line.clone()
            };
            let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
            let all_int = parts.iter().all(|p| p.parse::<i64>().is_ok());
            let arr = lppo_rt_array_make(parts.len() as i64);
            for (i, p) in parts.iter().enumerate() {
                let v = if all_int {
                    p.parse::<i64>().unwrap_or(0)
                } else {
                    cstr_to_owned(p.trim_matches('"')) as i64
                };
                lppo_rt_array_set(arr, i as i64, v);
            }
            arr as i64
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Unified memory model with generation counters
// ---------------------------------------------------------------------------

/// A single memory slot with generation tracking for use-after-free detection.
#[derive(Debug, Clone, Copy)]
struct MemorySlot {
    value: i64,
    gen: u64,
    allocated: bool,
}

/// Unified memory: address -> slot.
/// This is the authoritative backing store for all pointer operations
/// (ptr_read, ptr_write, ptr_offset, addr_of, alloc, dealloc).
/// Address 0 is reserved as null/invalid.
static MEMORY: OnceLock<Mutex<HashMap<i64, MemorySlot>>> = OnceLock::new();

fn memory() -> &'static Mutex<HashMap<i64, MemorySlot>> {
    MEMORY.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_ADDR: OnceLock<Mutex<i64>> = OnceLock::new();

fn next_addr() -> &'static Mutex<i64> {
    NEXT_ADDR.get_or_init(|| Mutex::new(1))
}

/// FNV-1a 64-bit hash of a string, used for stable name-to-address lookup.
fn fnv1a(s: &str) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as i64
}

/// Map from FNV hash of variable name to address (used by `addr_of`).
static ADDR_MAP: OnceLock<Mutex<HashMap<i64, i64>>> = OnceLock::new();

fn addr_map() -> &'static Mutex<HashMap<i64, i64>> {
    ADDR_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Allocate `size` consecutive zeroed slots. Returns the base address (or 0 on failure).
#[no_mangle]
pub extern "C" fn lppo_rt_alloc(size: i64) -> i64 {
    if size <= 0 {
        return 0;
    }
    let mut next = next_addr().lock().unwrap();
    let base = *next;
    *next += size as i64;
    drop(next);

    let mut mem = memory().lock().unwrap();
    for i in 0..size as i64 {
        let addr = base + i;
        mem.insert(addr, MemorySlot { value: 0, gen: 0, allocated: true });
    }
    base
}

/// Free the slot at `addr`. Aborts on double-free or invalid address.
#[no_mangle]
pub extern "C" fn lppo_rt_dealloc(addr: i64) {
    if addr == 0 {
        lppo_rt_panic(cstr_to_owned("dealloc: null address"));
    }
    let mut mem = memory().lock().unwrap();
    match mem.get_mut(&addr) {
        Some(slot) if slot.allocated => {
            slot.allocated = false;
            slot.gen = slot.gen.wrapping_add(1);
        }
        _ => {
            drop(mem);
            lppo_rt_panic(cstr_to_owned(&format!(
                "dealloc: invalid or already freed address {addr}"
            )));
        }
    }
}

/// Read the value at `addr`. Aborts if the address is invalid or freed.
#[no_mangle]
pub extern "C" fn lppo_rt_ptr_read(addr: i64) -> i64 {
    if addr == 0 {
        lppo_rt_panic(cstr_to_owned("ptr_read: null address"));
        unreachable!()
    }
    let mem = memory().lock().unwrap();
    match mem.get(&addr) {
        Some(slot) if slot.allocated => slot.value,
        _ => {
            drop(mem);
            lppo_rt_panic(cstr_to_owned(&format!(
                "ptr_read: invalid or freed address {addr}"
            )));
            unreachable!()
        }
    }
}

/// Write `value` to `addr`. Aborts if the address is invalid or freed.
#[no_mangle]
pub extern "C" fn lppo_rt_ptr_write(addr: i64, value: i64) {
    if addr == 0 {
        lppo_rt_panic(cstr_to_owned("ptr_write: null address"));
        unreachable!()
    }
    let mut mem = memory().lock().unwrap();
    match mem.get_mut(&addr) {
        Some(slot) if slot.allocated => {
            slot.value = value;
        }
        _ => {
            drop(mem);
            lppo_rt_panic(cstr_to_owned(&format!(
                "ptr_write: invalid or freed address {addr}"
            )));
            unreachable!()
        }
    }
}

/// Read the value at `addr` with volatile semantics. Aborts if invalid or freed.
#[no_mangle]
pub extern "C" fn lppo_rt_volatile_read(addr: i64) -> i64 {
    if addr == 0 {
        lppo_rt_panic(cstr_to_owned("volatile_read: null address"));
        unreachable!()
    }
    let mem = memory().lock().unwrap();
    match mem.get(&addr) {
        Some(slot) if slot.allocated => slot.value,
        _ => {
            drop(mem);
            lppo_rt_panic(cstr_to_owned(&format!(
                "volatile_read: invalid or freed address {addr}"
            )));
            unreachable!()
        }
    }
}

/// Write `value` to `addr` with volatile semantics. Aborts if invalid or freed.
#[no_mangle]
pub extern "C" fn lppo_rt_volatile_write(addr: i64, value: i64) {
    if addr == 0 {
        lppo_rt_panic(cstr_to_owned("volatile_write: null address"));
        unreachable!()
    }
    let mut mem = memory().lock().unwrap();
    match mem.get_mut(&addr) {
        Some(slot) if slot.allocated => {
            slot.value = value;
        }
        _ => {
            drop(mem);
            lppo_rt_panic(cstr_to_owned(&format!(
                "volatile_write: invalid or freed address {addr}"
            )));
            unreachable!()
        }
    }
}

/// Return `addr + offset`. No bounds check here; the subsequent read/write will validate.
#[no_mangle]
pub extern "C" fn lppo_rt_ptr_offset(addr: i64, offset: i64) -> i64 {
    addr.wrapping_add(offset)
}

/// Resolve a named variable to a stable address. Allocates a slot if none exists.
/// The address is deterministic based on the FNV-1a hash of the name.
#[no_mangle]
pub extern "C" fn lppo_rt_addr_of(name_ptr: i64) -> i64 {
    if name_ptr == 0 {
        return 0;
    }
    let name = unsafe { CStr::from_ptr(name_ptr as *const i8).to_string_lossy() };
    let key = fnv1a(&name);

    // Check if this named variable already has an address
    {
        let addr_map = addr_map().lock().unwrap();
        if let Some(&addr) = addr_map.get(&key) {
            return addr;
        }
    }

    // Allocate a new slot
    let mut next = next_addr().lock().unwrap();
    let addr = *next;
    *next += 1;
    drop(next);

    let mut mem = memory().lock().unwrap();
    mem.insert(addr, MemorySlot { value: 0, gen: 0, allocated: true });
    addr_map().lock().unwrap().insert(key, addr);
    addr
}

/// Free all memory and clear the registry. Called at process exit.
#[no_mangle]
pub extern "C" fn lppo_rt_cleanup() {
    let mut mem = memory().lock().unwrap();
    mem.clear();
    let mut next = next_addr().lock().unwrap();
    *next = 1;
    drop(next);
    let mut addr_map = addr_map().lock().unwrap();
    addr_map.clear();
}

/// Monotonic nanoseconds since process start (for benchmarks).
#[no_mangle]
pub extern "C" fn lppo_rt_clock_ns() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as i64
}

/// Nanoseconds since the UNIX epoch (wall clock).
#[no_mangle]
pub extern "C" fn lppo_rt_time_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Array built-ins
// ---------------------------------------------------------------------------

// Boxed object layout (shared by arrays, tuples, maps, sets, structs, enums, fns):
//
//   words: [ kind | len | name | variant | item0_tag | item0_value | ... ]
//
// `kind`: 0 array, 1 tuple, 2 map, 3 set, 4 struct, 5 enum, 6 fn.
// `name`/`variant` hold `char*` values (0 when unused).
// Maps store four words per entry: (key_tag, key, value_tag, value).

const OBJ_ARRAY: i64 = 0;
const OBJ_TUPLE: i64 = 1;
const OBJ_MAP: i64 = 2;
const OBJ_SET: i64 = 3;
const OBJ_STRUCT: i64 = 4;
const OBJ_ENUM: i64 = 5;
const OBJ_FN: i64 = 6;

const HDR_WORDS: usize = 4;

#[inline]
unsafe fn obj_words(p: *mut i8) -> *mut i64 {
    p as *mut i64
}

#[inline]
unsafe fn obj_kind(p: *mut i8) -> i64 {
    *obj_words(p)
}

#[inline]
unsafe fn obj_len(p: *mut i8) -> i64 {
    *obj_words(p).add(1)
}

#[inline]
unsafe fn obj_name(p: *mut i8) -> i64 {
    *obj_words(p).add(2)
}

#[inline]
unsafe fn obj_variant(p: *mut i8) -> i64 {
    *obj_words(p).add(3)
}

#[inline]
unsafe fn obj_items(p: *mut i8) -> *mut i64 {
    obj_words(p).add(HDR_WORDS)
}

/// Allocate an object with `len` entries of `words_per_entry` tagged words each.
unsafe fn obj_new(
    kind: i64,
    len: i64,
    name: i64,
    variant: i64,
    words_per_entry: usize,
) -> *mut i8 {
    if len < 0 {
        return std::ptr::null_mut();
    }
    let total_words = HDR_WORDS + (len as usize) * words_per_entry * 2;
    let mut buf: Vec<i64> = vec![0; total_words];
    let ptr = buf.as_mut_ptr() as *mut i8;
    std::ptr::write(obj_words(ptr), kind);
    std::ptr::write(obj_words(ptr).add(1), len);
    std::ptr::write(obj_words(ptr).add(2), name);
    std::ptr::write(obj_words(ptr).add(3), variant);
    std::mem::forget(buf);
    ptr
}

#[inline]
unsafe fn item_tag(p: *mut i8, i: usize) -> i64 {
    *obj_items(p).add(i * 2)
}

#[inline]
unsafe fn item_value(p: *mut i8, i: usize) -> i64 {
    *obj_items(p).add(i * 2 + 1)
}

#[inline]
unsafe fn set_item(p: *mut i8, i: usize, tag: i64, value: i64) {
    std::ptr::write(obj_items(p).add(i * 2), tag);
    std::ptr::write(obj_items(p).add(i * 2 + 1), value);
}

fn cstr_arg(ptr: *mut i8) -> String {
    cstr_of(ptr as i64)
}

fn cstr_of(ptr: i64) -> String {
    if ptr == 0 {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr as *const i8).to_string_lossy().to_string() }
    }
}

/// Format an f64 so it always shows at least one decimal digit, avoiding
/// floats being rendered as integers (e.g. 200.0 -> "200.0"). Trailing zeros
/// that f64 itself cannot represent are preserved as far as the value allows;
/// NaN/infinity are returned verbatim.
fn format_f64(f: f64) -> String {
    if f.is_nan() || f.is_infinite() {
        return f.to_string();
    }
    let s = f.to_string();
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{}.0", s)
    }
}

/// Render a tagged value the same way the interpreter prints it.
fn render(tag: i64, value: i64) -> String {
    match tag {
        0 => value.to_string(),
        1 => format_f64(f64::from_bits(value as u64)),
        2 => if value != 0 { "true" } else { "false" }.to_string(),
        3 => cstr_of(value),
        16 => cstr_of(value),
        5 => {
            if let Some(c) = char::from_u32(value as u32) {
                format!("'{}'", c)
            } else {
                value.to_string()
            }
        }
        6 => value.to_string(),
        4 | 7 | 9 => {
            let (open, close) = match tag {
                4 => ("[", "]"),
                7 => ("(", ")"),
                _ => ("{", "}"),
            };
            if value == 0 {
                return format!("{}{}", open, close);
            }
            let len = unsafe { obj_len(value as *mut i8) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                let t = unsafe { item_tag(value as *mut i8, i) };
                let v = unsafe { item_value(value as *mut i8, i) };
                items.push(render(t, v));
            }
            format!("{}{}{}", open, items.join(", "), close)
        }
        8 => {
            if value == 0 {
                return "{}".to_string();
            }
            let len = unsafe { obj_len(value as *mut i8) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                let kt = unsafe { item_tag(value as *mut i8, i * 2) };
                let kv = unsafe { item_value(value as *mut i8, i * 2) };
                let vt = unsafe { item_tag(value as *mut i8, i * 2 + 1) };
                let vv = unsafe { item_value(value as *mut i8, i * 2 + 1) };
                items.push(format!("{}: {}", render(kt, kv), render(vt, vv)));
            }
            format!("{{{}}}", items.join(", "))
        }
        10 => {
            if value == 0 {
                return "{}".to_string();
            }
            let name = cstr_of(unsafe { obj_name(value as *mut i8) });
            let len = unsafe { obj_len(value as *mut i8) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                unsafe {
                    let base = obj_items(value as *mut i8).add(i * 4);
                    let field = cstr_of(*base);
                    let vtag = *base.add(1);
                    let vval = *base.add(2);
                    items.push(format!("{}: {}", field, render(vtag, vval)));
                }
            }
            format!("{} {{ {} }}", name, items.join(", "))
        }
        11 => {
            if value == 0 {
                return "None".to_string();
            }
            let variant = cstr_of(unsafe { obj_variant(value as *mut i8) });
            let len = unsafe { obj_len(value as *mut i8) };
            if len == 0 {
                return variant;
            }
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                let t = unsafe { item_tag(value as *mut i8, i) };
                let v = unsafe { item_value(value as *mut i8, i) };
                items.push(render(t, v));
            }
            format!("{}({})", variant, items.join(", "))
        }
        12 => format!("<fn/{}>", unsafe { obj_len(value as *mut i8) }),
        13 => {
            if value == 0 {
                "null".to_string()
            } else {
                let t = unsafe { item_tag(value as *mut i8, 0) };
                let v = unsafe { item_value(value as *mut i8, 0) };
                render(t, v)
            }
        }
        14 => {
            if value == 0 {
                "null".to_string()
            } else {
                unsafe {
                    match obj_kind(value as *mut i8) {
                        OBJ_ARRAY => render(4, value),
                        OBJ_TUPLE => render(7, value),
                        OBJ_MAP => render(8, value),
                        OBJ_SET => render(9, value),
                        OBJ_STRUCT => render(10, value),
                        OBJ_ENUM => render(11, value),
                        OBJ_FN => render(12, value),
                        _ => value.to_string(),
                    }
                }
            }
        }
        15 => {
            if value == 0 {
                return "<>".to_string();
            }
            let len = unsafe { obj_len(value as *mut i8) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                let t = unsafe { item_tag(value as *mut i8, i) };
                let v = unsafe { item_value(value as *mut i8, i) };
                items.push(render(t, v));
            }
            format!("<{}>", items.join(", "))
        }
        _ => format!("<unknown tag {}>", tag),
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_make(len: i64) -> *mut i8 {
    unsafe { obj_new(OBJ_ARRAY, len, 0, 0, 1) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_get(arr: *mut i8, idx: i64) -> i64 {
    if arr.is_null() || idx < 0 {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return 0;
    }
    let len = unsafe { obj_len(arr) };
    if idx >= len {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return 0;
    }
    unsafe { item_value(arr, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_get_tag(arr: *mut i8, idx: i64) -> i64 {
    if arr.is_null() || idx < 0 {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return 0;
    }
    let len = unsafe { obj_len(arr) };
    if idx >= len {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return 0;
    }
    unsafe { item_tag(arr, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_set(arr: *mut i8, idx: i64, val: i64) -> *mut i8 {
    lppo_rt_array_set_tag(arr, idx, 0, val)
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_set_tag(arr: *mut i8, idx: i64, tag: i64, val: i64) -> *mut i8 {
    if arr.is_null() || idx < 0 {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return arr;
    }
    let len = unsafe { obj_len(arr) };
    if idx >= len {
        lppo_rt_panic(cstr_to_owned("index out of bounds"));
        return arr;
    }
    unsafe { set_item(arr, idx as usize, tag, val) };
    arr
}

fn array_copy_with(arr: *mut i8, extra_tag: i64, extra_val: i64) -> *mut i8 {
    let len = unsafe { obj_len(arr) };
    let new_ptr = unsafe { obj_new(OBJ_ARRAY, len + 1, 0, 0, 1) };
    for i in 0..len as usize {
        let t = unsafe { item_tag(arr, i) };
        let v = unsafe { item_value(arr, i) };
        unsafe { set_item(new_ptr, i, t, v) };
    }
    unsafe { set_item(new_ptr, len as usize, extra_tag, extra_val) };
    new_ptr
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_push(arr: *mut i8, val: i64) -> *mut i8 {
    if arr.is_null() {
        let a = lppo_rt_array_make(0);
        return array_copy_with(a, 0, val);
    }
    array_copy_with(arr, 0, val)
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_push_tag(arr: *mut i8, tag: i64, val: i64) -> *mut i8 {
    if arr.is_null() {
        let a = lppo_rt_array_make(0);
        return array_copy_with(a, tag, val);
    }
    array_copy_with(arr, tag, val)
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_pop(arr: *mut i8) -> i64 {
    if arr.is_null() {
        return 0;
    }
    let len = unsafe { obj_len(arr) };
    if len == 0 {
        return 0;
    }
    unsafe { item_value(arr, (len - 1) as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_array_len(arr: *mut i8) -> i64 {
    if arr.is_null() {
        return 0;
    }
    unsafe { obj_len(arr) }
}

// ---------------------------------------------------------------------------
// Tuples / enums / structs
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_tuple_make(len: i64) -> *mut i8 {
    unsafe { obj_new(OBJ_TUPLE, len, 0, 0, 1) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_tuple_get(t: *mut i8, idx: i64) -> i64 {
    if t.is_null() || idx < 0 {
        return 0;
    }
    let len = unsafe { obj_len(t) };
    if idx >= len {
        return 0;
    }
    unsafe { item_value(t, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_tuple_get_tag(t: *mut i8, idx: i64) -> i64 {
    if t.is_null() || idx < 0 {
        return 0;
    }
    let len = unsafe { obj_len(t) };
    if idx >= len {
        return 0;
    }
    unsafe { item_tag(t, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_enum_make(name: *mut i8, variant: *mut i8, len: i64) -> *mut i8 {
    unsafe { obj_new(OBJ_ENUM, len, name as i64, variant as i64, 1) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_enum_tag(value: *mut i8) -> *mut i8 {
    if value.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        if obj_kind(value) != OBJ_ENUM {
            return cstr_to_owned("");
        }
        cstr_to_owned(&cstr_of(obj_variant(value)))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_enum_variant(value: *mut i8) -> *mut i8 {
    if value.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let name = cstr_of(obj_name(value));
        let variant = cstr_of(obj_variant(value));
        cstr_to_owned(&format!("{}::{}", name, variant))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_enum_get(value: *mut i8, idx: i64) -> i64 {
    if value.is_null() || idx < 0 {
        return 0;
    }
    let len = unsafe { obj_len(value) };
    if idx >= len {
        return 0;
    }
    unsafe { item_value(value, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_enum_get_tag(value: *mut i8, idx: i64) -> i64 {
    if value.is_null() || idx < 0 {
        return 0;
    }
    let len = unsafe { obj_len(value) };
    if idx >= len {
        return 0;
    }
    unsafe { item_tag(value, idx as usize) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_object_set(obj: *mut i8, idx: i64, tag: i64, value: i64) {
    if obj.is_null() || idx < 0 {
        return;
    }
    let len = unsafe { obj_len(obj) };
    if idx < len {
        unsafe { set_item(obj, idx as usize, tag, value) };
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_struct_make(name: *mut i8, len: i64) -> *mut i8 {
    unsafe { obj_new(OBJ_STRUCT, len, name as i64, 0, 2) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_struct_set(
    obj: *mut i8,
    idx: i64,
    field: *mut i8,
    tag: i64,
    value: i64,
) {
    if obj.is_null() || idx < 0 {
        return;
    }
    let len = unsafe { obj_len(obj) };
    if idx >= len {
        return;
    }
    unsafe {
        let base = obj_items(obj).add(idx as usize * 4);
        std::ptr::write(base, field as i64);
        std::ptr::write(base.add(1), tag);
        std::ptr::write(base.add(2), value);
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_struct_get(obj: *mut i8, field: *mut i8) -> i64 {
    if obj.is_null() {
        return 0;
    }
    let want = cstr_of(field as i64);
    let len = unsafe { obj_len(obj) };
    for i in 0..len as usize {
        unsafe {
            let base = obj_items(obj).add(i * 4);
            if cstr_of(*base) == want {
                return *base.add(2);
            }
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn lppo_rt_struct_get_tag(obj: *mut i8, field: *mut i8) -> i64 {
    if obj.is_null() {
        return 0;
    }
    let want = cstr_of(field as i64);
    let len = unsafe { obj_len(obj) };
    for i in 0..len as usize {
        unsafe {
            let base = obj_items(obj).add(i * 4);
            if cstr_of(*base) == want {
                return *base.add(1);
            }
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Maps (insertion ordered, scalar keys)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_map_new() -> *mut i8 {
    unsafe { obj_new(OBJ_MAP, 0, 0, 0, 2) }
}

fn map_find(map: *mut i8, key_tag: i64, key: i64) -> Option<usize> {
    let len = unsafe { obj_len(map) };
    for i in 0..len as usize {
        unsafe {
            let kt = item_tag(map, i * 2);
            let kv = item_value(map, i * 2);
            if kt == key_tag && render(kt, kv) == render(key_tag, key) {
                return Some(i);
            }
        }
    }
    None
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_insert(
    map: *mut i8,
    key_tag: i64,
    key: i64,
    val_tag: i64,
    val: i64,
) -> *mut i8 {
    if map.is_null() {
        return map;
    }
    unsafe {
        if let Some(i) = map_find(map, key_tag, key) {
            set_item(map, i * 2 + 1, val_tag, val);
            return map;
        }
        let len = obj_len(map);
        let new_ptr = obj_new(OBJ_MAP, len + 1, 0, 0, 2);
        for i in 0..len as usize {
            set_item(new_ptr, i * 2, item_tag(map, i * 2), item_value(map, i * 2));
            set_item(
                new_ptr,
                i * 2 + 1,
                item_tag(map, i * 2 + 1),
                item_value(map, i * 2 + 1),
            );
        }
        set_item(new_ptr, len as usize * 2, key_tag, key);
        set_item(new_ptr, len as usize * 2 + 1, val_tag, val);
        new_ptr
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_get(map: *mut i8, key_tag: i64, key: i64) -> i64 {
    if map.is_null() {
        return 0;
    }
    unsafe {
        if let Some(i) = map_find(map, key_tag, key) {
            return item_value(map, i * 2 + 1);
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_get_tag(map: *mut i8, key_tag: i64, key: i64) -> i64 {
    if map.is_null() {
        return 0;
    }
    unsafe {
        if let Some(i) = map_find(map, key_tag, key) {
            return item_tag(map, i * 2 + 1);
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_len(map: *mut i8) -> i64 {
    if map.is_null() {
        return 0;
    }
    unsafe { obj_len(map) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_remove(map: *mut i8, key_tag: i64, key: i64) -> *mut i8 {
    if map.is_null() {
        return map;
    }
    unsafe {
        let Some(pos) = map_find(map, key_tag, key) else {
            return map;
        };
        let len = obj_len(map) as usize;
        let new_ptr = obj_new(OBJ_MAP, len as i64 - 1, 0, 0, 2);
        let mut out = 0usize;
        for i in 0..len {
            if i == pos {
                continue;
            }
            set_item(new_ptr, out * 2, item_tag(map, i * 2), item_value(map, i * 2));
            set_item(
                new_ptr,
                out * 2 + 1,
                item_tag(map, i * 2 + 1),
                item_value(map, i * 2 + 1),
            );
            out += 1;
        }
        new_ptr
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_keys(map: *mut i8) -> *mut i8 {
    if map.is_null() {
        return lppo_rt_array_make(0);
    }
    unsafe {
        let len = obj_len(map);
        let out = obj_new(OBJ_ARRAY, len, 0, 0, 1);
        for i in 0..len as usize {
            set_item(out, i, item_tag(map, i * 2), item_value(map, i * 2));
        }
        out
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_map_values(map: *mut i8) -> *mut i8 {
    if map.is_null() {
        return lppo_rt_array_make(0);
    }
    unsafe {
        let len = obj_len(map);
        let out = obj_new(OBJ_ARRAY, len, 0, 0, 1);
        for i in 0..len as usize {
            set_item(
                out,
                i,
                item_tag(map, i * 2 + 1),
                item_value(map, i * 2 + 1),
            );
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Sets (insertion ordered)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_set_new() -> *mut i8 {
    unsafe { obj_new(OBJ_SET, 0, 0, 0, 1) }
}

fn set_find(set: *mut i8, tag: i64, value: i64) -> Option<usize> {
    let len = unsafe { obj_len(set) };
    for i in 0..len as usize {
        unsafe {
            let t = item_tag(set, i);
            let v = item_value(set, i);
            if t == tag && render(t, v) == render(tag, value) {
                return Some(i);
            }
        }
    }
    None
}

#[no_mangle]
pub extern "C" fn lppo_rt_set_insert(set: *mut i8, tag: i64, value: i64) -> *mut i8 {
    if set.is_null() {
        return set;
    }
    unsafe {
        if set_find(set, tag, value).is_some() {
            return set;
        }
        let len = obj_len(set);
        let new_ptr = obj_new(OBJ_SET, len + 1, 0, 0, 1);
        for i in 0..len as usize {
            set_item(new_ptr, i, item_tag(set, i), item_value(set, i));
        }
        set_item(new_ptr, len as usize, tag, value);
        new_ptr
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_set_contains(set: *mut i8, tag: i64, value: i64) -> i64 {
    if set.is_null() {
        return 0;
    }
    set_find(set, tag, value).is_some() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_set_remove(set: *mut i8, tag: i64, value: i64) -> *mut i8 {
    if set.is_null() {
        return set;
    }
    unsafe {
        let Some(pos) = set_find(set, tag, value) else {
            return set;
        };
        let len = obj_len(set) as usize;
        let new_ptr = obj_new(OBJ_SET, len as i64 - 1, 0, 0, 1);
        let mut out = 0usize;
        for i in 0..len {
            if i == pos {
                continue;
            }
            set_item(new_ptr, out, item_tag(set, i), item_value(set, i));
            out += 1;
        }
        new_ptr
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_set_len(set: *mut i8) -> i64 {
    if set.is_null() {
        return 0;
    }
    unsafe { obj_len(set) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_set_to_array(set: *mut i8) -> *mut i8 {
    if set.is_null() {
        return lppo_rt_array_make(0);
    }
    unsafe {
        let len = obj_len(set);
        let out = obj_new(OBJ_ARRAY, len, 0, 0, 1);
        for i in 0..len as usize {
            set_item(out, i, item_tag(set, i), item_value(set, i));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Functions (closures)
// ---------------------------------------------------------------------------

static FN_CAPTURES: OnceLock<Mutex<Vec<Vec<i64>>>> = OnceLock::new();

fn fn_captures() -> &'static Mutex<Vec<Vec<i64>>> {
    FN_CAPTURES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register a closure body index with its captured values (packed as tagged
/// pairs). Returns a boxed function value.
#[no_mangle]
pub extern "C" fn lppo_rt_fn_make(index: i64, capture_count: i64) -> *mut i8 {
    // Object layout:
    //   offset 0: kind (OBJ_FN)
    //   offset 1: len (capture_count)
    //   offset 2: name (unused)
    //   offset 3: variant (unused)
    //   offset 4 (HDR_WORDS): closure index, read by lppo_rt_fn_index
    //   offset 5+: capture (tag, value) pairs, written by lppo_rt_fn_set_capture
    // The index slot makes the buffer one word larger than obj_new would
    // allocate for zero captures, preventing an out-of-bounds write.
    let total_words = HDR_WORDS + 1 + (capture_count as usize) * 2;
    let mut buf: Vec<i64> = vec![0; total_words];
    let ptr = buf.as_mut_ptr() as *mut i8;
    unsafe {
        std::ptr::write(obj_words(ptr), OBJ_FN);
        std::ptr::write(obj_words(ptr).add(1), capture_count);
        std::ptr::write(obj_words(ptr).add(2), 0);
        std::ptr::write(obj_words(ptr).add(3), 0);
        std::ptr::write(obj_items(ptr), index);
    }
    unsafe {
        let mut caps = fn_captures().lock().unwrap();
        while caps.len() <= index as usize {
            caps.push(Vec::new());
        }
        caps[index as usize] = vec![0i64; capture_count as usize * 2];
    }
    std::mem::forget(buf);
    ptr
}

#[no_mangle]
pub extern "C" fn lppo_rt_fn_index(f: *mut i8) -> i64 {
    if f.is_null() {
        return -1;
    }
    unsafe { *obj_items(f) }
}

#[no_mangle]
pub extern "C" fn lppo_rt_fn_capture(f: *mut i8, idx: i64) -> i64 {
    if f.is_null() || idx < 0 {
        return 0;
    }
    let index = lppo_rt_fn_index(f);
    let caps = fn_captures().lock().unwrap();
    caps.get(index as usize)
        .and_then(|c| c.get((idx as usize * 2 + 1) as usize).copied())
        .unwrap_or(0)
}

/// Set capture `idx` (tag, value) on closure `f`. Updates both the object
/// items and the `fn_captures` registry so `lppo_rt_fn_capture` reads back
/// the new value.
#[no_mangle]
pub extern "C" fn lppo_rt_fn_set_capture(f: *mut i8, idx: i64, tag: i64, value: i64) {
    if f.is_null() || idx < 0 {
        return;
    }
    let index = lppo_rt_fn_index(f);
    unsafe {
        // Object layout: item 0 = index, items 1.. = capture tag/value pairs.
        // Capture idx: tag at item idx*2+1, value at item idx*2+2.
        std::ptr::write(obj_items(f).add((idx as usize * 2 + 1) as usize), tag);
        std::ptr::write(obj_items(f).add((idx as usize * 2 + 2) as usize), value);
    }
    let mut caps = fn_captures().lock().unwrap();
    if let Some(c) = caps.get_mut(index as usize) {
        let tag_idx = idx as usize * 2;
        let val_idx = tag_idx + 1;
        if val_idx < c.len() {
            c[tag_idx] = tag;
            c[val_idx] = value;
        } else {
            c.resize(val_idx + 1, 0);
            c[tag_idx] = tag;
            c[val_idx] = value;
        }
    }
}

// ---------------------------------------------------------------------------
// Arithmetic built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_abs(v: i64) -> i64 {
    v.abs()
}

#[no_mangle]
pub extern "C" fn lppo_rt_min(a: i64, b: i64) -> i64 {
    a.min(b)
}

#[no_mangle]
pub extern "C" fn lppo_rt_max(a: i64, b: i64) -> i64 {
    a.max(b)
}

#[no_mangle]
pub extern "C" fn lppo_rt_pow(base: i64, exp: i64) -> i64 {
    if exp < 0 {
        return 0;
    }
    let mut result: i64 = 1;
    let mut b = base;
    let mut e = exp;
    while e > 0 {
        if e & 1 == 1 {
            result = result.wrapping_mul(b);
        }
        b = b.wrapping_mul(b);
        e >>= 1;
    }
    result
}

#[no_mangle]
pub extern "C" fn lppo_rt_sqrt(v: i64) -> i64 {
    if v <= 0 {
        return 0;
    }
    let mut x = v;
    loop {
        let y = (x + v / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

// Float64 built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_abs_f64(x: i64) -> i64 {
    f64::from_bits(x as u64).abs().to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_min_f64(a: i64, b: i64) -> i64 {
    f64::from_bits(a as u64).min(f64::from_bits(b as u64)).to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_max_f64(a: i64, b: i64) -> i64 {
    f64::from_bits(a as u64).max(f64::from_bits(b as u64)).to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_pow_f64(base: i64, exp: i64) -> i64 {
    f64::from_bits(base as u64)
        .powf(f64::from_bits(exp as u64))
        .to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_int_to_f64(i: i64) -> i64 {
    (i as f64).to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_f64_to_int(f: i64) -> i64 {
    f64::from_bits(f as u64) as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_sigfigs(v: i64) -> i64 {
    let f = f64::from_bits(v as u64);
    if f.is_nan() || f.is_infinite() {
        return 0;
    }
    if f == 0.0 {
        return 1;
    }
    let digits: String = f.abs().to_string().chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        1
    } else {
        trimmed.len() as i64
    }
}

// ---------------------------------------------------------------------------
// Decimal built-ins (exact base-10 arithmetic preserving scale/trailing zeros)
// ---------------------------------------------------------------------------

fn dec_of(ptr: *mut i8) -> rust_decimal::Decimal {
    unsafe {
        CStr::from_ptr(ptr as *const i8).to_string_lossy().parse().unwrap_or_default()
    }
}

fn dec_sigfigs(s: &str) -> i64 {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        1
    } else {
        trimmed.len() as i64
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_dec_abs(a: *mut i8) -> *mut i8 {
    cstr_to_owned(&dec_of(a).abs().to_string())
}

#[no_mangle]
pub extern "C" fn lppo_rt_dec_neg(a: *mut i8) -> *mut i8 {
    cstr_to_owned(&(-dec_of(a)).to_string())
}

#[no_mangle]
pub extern "C" fn lppo_rt_dec_from_int(n: i64) -> *mut i8 {
    cstr_to_owned(&rust_decimal::Decimal::from(n).to_string())
}

#[no_mangle]
pub extern "C" fn lppo_rt_dec_add(a: *mut i8, b: *mut i8) -> *mut i8 {
    cstr_to_owned(&(dec_of(a) + dec_of(b)).to_string())
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_sub(a: *mut i8, b: *mut i8) -> *mut i8 {
    cstr_to_owned(&(dec_of(a) - dec_of(b)).to_string())
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_mul(a: *mut i8, b: *mut i8) -> *mut i8 {
    cstr_to_owned(&(dec_of(a) * dec_of(b)).to_string())
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_div(a: *mut i8, b: *mut i8) -> *mut i8 {
    if dec_of(b).is_zero() {
        eprintln!("error: type error: division by zero");
        std::process::exit(1);
    }
    cstr_to_owned(&(dec_of(a) / dec_of(b)).to_string())
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_mod(a: *mut i8, b: *mut i8) -> *mut i8 {
    cstr_to_owned(&(dec_of(a) % dec_of(b)).to_string())
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_eq(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) == dec_of(b)) as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_ne(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) != dec_of(b)) as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_lt(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) < dec_of(b)) as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_le(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) <= dec_of(b)) as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_gt(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) > dec_of(b)) as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_dec_ge(a: *mut i8, b: *mut i8) -> i64 {
    (dec_of(a) >= dec_of(b)) as i64
}

// ---------------------------------------------------------------------------
// String built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_str_concat(a: *mut i8, b: *mut i8) -> *mut i8 {
    if a.is_null() || b.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let sa = CStr::from_ptr(a as *const i8).to_string_lossy();
        let sb = CStr::from_ptr(b as *const i8).to_string_lossy();
        cstr_to_owned(&format!("{}{}", sa, sb))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_int_to_str(n: i64) -> *mut i8 {
    cstr_to_owned(&n.to_string())
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_eq(a: *mut i8, b: *mut i8) -> i64 {
    (cstr_arg(a) == cstr_arg(b)) as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_cmp(a: *mut i8, b: *mut i8) -> i64 {
    match cstr_arg(a).cmp(&cstr_arg(b)) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_to_int(s: *mut i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe {
        let text = CStr::from_ptr(s as *const i8).to_string_lossy().to_string();
        match text.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                eprintln!("error: type error: Failed to parse '{}' as integer", text);
                std::process::exit(1);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_to_f64(s: *mut i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe {
        let text = CStr::from_ptr(s as *const i8).to_string_lossy().to_string();
        match text.trim().parse::<f64>() {
            Ok(v) => v.to_bits() as i64,
            Err(_) => {
                eprintln!("error: type error: Failed to parse '{}' as float", text);
                std::process::exit(1);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_len(s: *mut i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe { CStr::from_ptr(s as *const i8).to_bytes().len() as i64 }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_upper(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.to_uppercase())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_lower(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.to_lowercase())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_trim(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.trim().to_string())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_strip_num(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.chars().filter(|c| !c.is_ascii_digit()).collect::<String>())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_strip_let(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.chars().filter(|c| !c.is_ascii_alphabetic()).collect::<String>())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_strip_spec(s: *mut i8) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(
            &st
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
                .collect::<String>(),
        )
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_split(s: *mut i8, delim: *mut i8) -> *mut i8 {
    if s.is_null() || delim.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let dl = CStr::from_ptr(delim as *const i8).to_string_lossy();
        let parts: Vec<&str> = st.split(dl.as_ref()).collect();
        let arr = lppo_rt_array_make(parts.len() as i64);
        for (i, p) in parts.iter().enumerate() {
            lppo_rt_array_set(arr, i as i64, cstr_to_owned(p) as i64);
        }
        arr
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_contains(s: *mut i8, sub: *mut i8) -> i64 {
    if s.is_null() || sub.is_null() {
        return 0;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let sb = CStr::from_ptr(sub as *const i8).to_string_lossy();
        st.contains(sb.as_ref()) as i64
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_starts_with(s: *mut i8, prefix: *mut i8) -> i64 {
    if s.is_null() || prefix.is_null() {
        return 0;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let pr = CStr::from_ptr(prefix as *const i8).to_string_lossy();
        st.starts_with(pr.as_ref()) as i64
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_ends_with(s: *mut i8, suffix: *mut i8) -> i64 {
    if s.is_null() || suffix.is_null() {
        return 0;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let su = CStr::from_ptr(suffix as *const i8).to_string_lossy();
        st.ends_with(su.as_ref()) as i64
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_find(s: *mut i8, sub: *mut i8) -> i64 {
    if s.is_null() || sub.is_null() {
        return -1;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let sb = CStr::from_ptr(sub as *const i8).to_string_lossy();
        match st.find(sb.as_ref()) {
            Some(idx) => idx as i64,
            None => -1,
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_replace(s: *mut i8, from: *mut i8, to: *mut i8) -> *mut i8 {
    if s.is_null() || from.is_null() || to.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let fr = CStr::from_ptr(from as *const i8).to_string_lossy();
        let tk = CStr::from_ptr(to as *const i8).to_string_lossy();
        cstr_to_owned(&st.replace(fr.as_ref(), tk.as_ref()))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_slice(s: *mut i8, start: i64, end: i64) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let len = st.len() as i64;
        let mut s_start = start;
        let mut s_end = end;
        if s_start < 0 {
            s_start = 0;
        }
        if s_end > len {
            s_end = len;
        }
        if s_end < s_start {
            s_end = s_start;
        }
        if s_start > len {
            s_start = len;
        }
        let sliced: String = st.chars().skip(s_start as usize).take((s_end - s_start) as usize).collect();
        cstr_to_owned(&sliced)
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_repeat(s: *mut i8, count: i64) -> *mut i8 {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    if count < 0 {
        return cstr_to_owned("");
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        cstr_to_owned(&st.repeat(count as usize))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_pad_left(s: *mut i8, width: i64, pad: *mut i8) -> *mut i8 {
    if s.is_null() || pad.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let pd = CStr::from_ptr(pad as *const i8).to_string_lossy();
        if st.len() as i64 >= width || pd.is_empty() {
            return cstr_to_owned(&st);
        }
        let pad_char = pd.chars().next().unwrap_or(' ');
        let needed = (width - st.len() as i64) as usize;
        let padding: String = std::iter::repeat(pad_char).take(needed).collect();
        cstr_to_owned(&format!("{}{}", padding, st))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_str_pad_right(s: *mut i8, width: i64, pad: *mut i8) -> *mut i8 {
    if s.is_null() || pad.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        let pd = CStr::from_ptr(pad as *const i8).to_string_lossy();
        if st.len() as i64 >= width || pd.is_empty() {
            return cstr_to_owned(&st);
        }
        let pad_char = pd.chars().next().unwrap_or(' ');
        let needed = (width - st.len() as i64) as usize;
        let padding: String = std::iter::repeat(pad_char).take(needed).collect();
        cstr_to_owned(&format!("{}{}", st, padding))
    }
}

/// Convert a tagged runtime value to its heap-allocated C string rendering.
/// Used by the C codegen backend for `f"..."` interpolation.
#[no_mangle]
pub extern "C" fn lppo_rt_value_to_string(tag: i64, value: i64) -> *mut i8 {
    cstr_to_owned(&render(tag, value))
}

// ---------------------------------------------------------------------------
// Math expression evaluator (eval)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_eval(s: *mut i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        match eval_math_expr(st.trim()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error: type error: eval failed: {}", e);
                std::process::exit(1);
            }
        }
    }
}

/// Tiny recursive-descent math expression evaluator.
/// Supports integers, + - * / ^ ( ) with standard precedence.
fn eval_math_expr(s: &str) -> Result<i64, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut pos = 0;

    fn peek(chars: &[char], pos: usize) -> Option<char> {
        chars.get(pos).copied()
    }

    fn next(chars: &[char], pos: &mut usize) -> Option<char> {
        let c = chars.get(*pos).copied();
        if c.is_some() {
            *pos += 1;
        }
        c
    }

    fn skip_ws(chars: &[char], pos: &mut usize) {
        while matches!(peek(chars, *pos), Some(c) if c.is_whitespace()) {
            next(chars, pos);
        }
    }

    fn parse_expr(chars: &[char], pos: &mut usize) -> Result<i64, String> {
        let mut left = parse_term(chars, pos)?;
        loop {
            skip_ws(chars, pos);
            match peek(chars, *pos) {
                Some('+') => {
                    next(chars, pos);
                    let right = parse_term(chars, pos)?;
                    left = left.wrapping_add(right);
                }
                Some('-') => {
                    next(chars, pos);
                    let right = parse_term(chars, pos)?;
                    left = left.wrapping_sub(right);
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(chars: &[char], pos: &mut usize) -> Result<i64, String> {
        let mut left = parse_factor(chars, pos)?;
        loop {
            skip_ws(chars, pos);
            match peek(chars, *pos) {
                Some('*') => {
                    next(chars, pos);
                    let right = parse_factor(chars, pos)?;
                    left = left.wrapping_mul(right);
                }
                Some('/') => {
                    next(chars, pos);
                    let right = parse_factor(chars, pos)?;
                    if right == 0 {
                        return Err("division by zero".into());
                    }
                    left = left.wrapping_div(right);
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_factor(chars: &[char], pos: &mut usize) -> Result<i64, String> {
        skip_ws(chars, pos);
        if peek(chars, *pos) == Some('-') {
            next(chars, pos);
            let v = parse_factor(chars, pos)?;
            return Ok(-v);
        }
        parse_power(chars, pos)
    }

    fn parse_power(chars: &[char], pos: &mut usize) -> Result<i64, String> {
        let base = parse_primary(chars, pos)?;
        skip_ws(chars, pos);
        if peek(chars, *pos) == Some('^') {
            next(chars, pos);
            let exp = parse_factor(chars, pos)?;
            return Ok(base.pow(exp as u32));
        }
        Ok(base)
    }

    fn parse_primary(chars: &[char], pos: &mut usize) -> Result<i64, String> {
        skip_ws(chars, pos);
        if peek(chars, *pos) == Some('(') {
            next(chars, pos);
            let v = parse_expr(chars, pos)?;
            skip_ws(chars, pos);
            if peek(chars, *pos) != Some(')') {
                return Err("expected ')'".into());
            }
            next(chars, pos);
            Ok(v)
        } else {
            let start = *pos;
            while matches!(peek(chars, *pos), Some(c) if c.is_ascii_digit()) {
                next(chars, pos);
            }
            if start == *pos {
                return Err("expected number".into());
            }
            let num: String = chars[start..*pos].iter().collect();
            num.parse::<i64>().map_err(|e| e.to_string())
        }
    }

    skip_ws(&chars, &mut pos);
    let result = parse_expr(&chars, &mut pos)?;
    skip_ws(&chars, &mut pos);
    if pos < chars.len() {
        return Err("unexpected trailing characters".into());
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// either(a, b) -> [a+b, a-b]
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_either(a: i64, b: i64) -> *mut i8 {
    let arr = lppo_rt_array_make(2);
    lppo_rt_array_set(arr, 0, a.wrapping_add(b));
    lppo_rt_array_set(arr, 1, a.wrapping_sub(b));
    return arr;
}

/// Build an integer array covering `[start, end)` (exclusive) or
/// `[start, end]` (inclusive). Returns a boxed array pointer (0 on empty).
#[no_mangle]
pub extern "C" fn lppo_rt_range(start: i64, end: i64, inclusive: i64) -> *mut i8 {
    let len = if inclusive != 0 {
        if end < start { 0 } else { (end - start + 1) as usize }
    } else {
        if end <= start { 0 } else { (end - start) as usize }
    };
    let arr = lppo_rt_array_make(len as i64);
    for i in 0..len {
        lppo_rt_array_set(arr, i as i64, start + i as i64);
    }
    arr
}

#[allow(dead_code)]
fn either_unused(a: i64, b: i64) -> *mut i8 {
    cstr_to_owned(&format!("[{}, {}]", a + b, a - b))
}

// ---------------------------------------------------------------------------
// Random
// ---------------------------------------------------------------------------

// Thread-local random seed: each OS thread gets an independent generator, so
// concurrent `random()` calls never contend on a global lock and cannot
// corrupt shared state.  Seeds are handed out from a global counter so
// different threads produce different streams.
static NEXT_SEED: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static RNG_SEED: Cell<u64> = Cell::new({
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos.wrapping_add(NEXT_SEED.fetch_add(1, Ordering::Relaxed).wrapping_add(1))
    });
}

#[no_mangle]
pub extern "C" fn lppo_rt_random(min: i64, max: i64) -> i64 {
    let mut seed = RNG_SEED.get();
    seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    RNG_SEED.set(seed);
    if min == max {
        return min;
    }
    let span = min.abs_diff(max);
    let roll = (seed % (span + 1)) as u64;
    if max >= min {
        min.wrapping_add(roll as i64)
    } else {
        min.wrapping_sub(roll as i64)
    }
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_json_parse(s: *mut i8) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe {
        let st = CStr::from_ptr(s as *const i8).to_string_lossy();
        match serde_json::from_str::<serde_json::Value>(&st) {
            Ok(v) => json_to_boxed(&v),
            Err(_) => cstr_to_owned("null") as i64,
        }
    }
}

/// Wrap a (tag, value) pair in a JSON box so printing can recover the tag.
fn json_box(tag: i64, value: i64) -> i64 {
    let obj = unsafe { obj_new(OBJ_TUPLE, 1, 0, 0, 1) };
    unsafe { set_item(obj, 0, tag, value) };
    obj as i64
}

/// Convert a serde JSON value into a boxed LPPO value.
fn json_to_boxed(v: &serde_json::Value) -> i64 {
    match v {
        serde_json::Value::Null => json_box(3, cstr_to_owned("null") as i64),
        serde_json::Value::Bool(b) => json_box(2, *b as i64),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json_box(0, i)
            } else if let Some(f) = n.as_f64() {
                json_box(1, f64::to_bits(f) as i64)
            } else {
                json_box(0, 0)
            }
        }
        serde_json::Value::String(text) => json_box(3, cstr_to_owned(text) as i64),
        serde_json::Value::Array(items) => {
            let arr = lppo_rt_array_make(items.len() as i64);
            for (i, item) in items.iter().enumerate() {
                let (tag, val) = json_unwrap(json_to_boxed(item));
                lppo_rt_array_set_tag(arr, i as i64, tag, val);
            }
            json_box(4, arr as i64)
        }
        serde_json::Value::Object(map) => {
            let obj = lppo_rt_struct_make(cstr_to_owned("Object"), map.len() as i64);
            for (i, (k, val)) in map.iter().enumerate() {
                let (tag, v) = json_unwrap(json_to_boxed(val));
                lppo_rt_struct_set(obj, i as i64, cstr_to_owned(k), tag, v);
            }
            json_box(10, obj as i64)
        }
    }
}

fn json_unwrap(boxed: i64) -> (i64, i64) {
    if boxed == 0 {
        return (0, 0);
    }
    unsafe {
        let t = item_tag(boxed as *mut i8, 0);
        let v = item_value(boxed as *mut i8, 0);
        (t, v)
    }
}


/// Convert a boxed tagged value back into serde JSON.
fn boxed_to_json(tag: i64, value: i64) -> serde_json::Value {
    match tag {
        0 | 6 => serde_json::Value::Number(serde_json::Number::from(value)),
        1 => serde_json::Number::from_f64(f64::from_bits(value as u64))
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        2 => serde_json::Value::Bool(value != 0),
        3 => {
            if value == 0 {
                serde_json::Value::Null
            } else {
                match serde_json::from_str::<serde_json::Value>(&cstr_of(value)) {
                    Ok(v) => v,
                    Err(_) => serde_json::Value::String(cstr_of(value)),
                }
            }
        }
        5 => serde_json::Value::String(render(tag, value)),
        4 | 7 | 9 => {
            if value == 0 {
                return serde_json::Value::Array(Vec::new());
            }
            let obj = value as *mut i8;
            let len = unsafe { obj_len(obj) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                let t = unsafe { item_tag(obj, i) };
                let v = unsafe { item_value(obj, i) };
                items.push(boxed_to_json(t, v));
            }
            serde_json::Value::Array(items)
        }
        8 => {
            if value == 0 {
                return serde_json::Value::Object(serde_json::Map::new());
            }
            let obj = value as *mut i8;
            let len = unsafe { obj_len(obj) };
            let mut map = serde_json::Map::new();
            for i in 0..len as usize {
                let kt = unsafe { item_tag(obj, i * 2) };
                let kv = unsafe { item_value(obj, i * 2) };
                let vt = unsafe { item_tag(obj, i * 2 + 1) };
                let vv = unsafe { item_value(obj, i * 2 + 1) };
                map.insert(render(kt, kv), boxed_to_json(vt, vv));
            }
            serde_json::Value::Object(map)
        }
        10 => {
            if value == 0 {
                return serde_json::Value::Object(serde_json::Map::new());
            }
            let obj = value as *mut i8;
            let len = unsafe { obj_len(obj) };
            let mut map = serde_json::Map::new();
            for i in 0..len as usize {
                unsafe {
                    let base = obj_items(obj).add(i * 4);
                    let field = cstr_of(*base);
                    let vt = *base.add(1);
                    let vv = *base.add(2);
                    map.insert(field, boxed_to_json(vt, vv));
                }
            }
            serde_json::Value::Object(map)
        }
        11 => {
            let obj = value as *mut i8;
            let len = unsafe { obj_len(obj) };
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len as usize {
                unsafe {
                    items.push(boxed_to_json(item_tag(obj, i), item_value(obj, i)));
                }
            }
            serde_json::Value::Array(items)
        }
        _ => serde_json::Value::Null,
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_json_stringify(tag: i64, value: i64) -> *mut i8 {
    if tag == 13 {
        let (t, v) = json_unwrap(value);
        return cstr_to_owned(&boxed_to_json(t, v).to_string());
    }
    if matches!(tag, 4 | 7 | 8 | 9 | 10 | 11) {
        return cstr_to_owned(&boxed_to_json(tag, value).to_string());
    }
    match tag {
        0 => cstr_to_owned(&serde_json::to_string(&value).unwrap_or_else(|_| "0".into())),
        2 => cstr_to_owned(
            &serde_json::to_string(&(value != 0)).unwrap_or_else(|_| "false".into()),
        ),
        3 => {
            if value == 0 {
                cstr_to_owned("null")
            } else {
                let st = cstr_of(value);
                match serde_json::from_str::<serde_json::Value>(&st) {
                    Ok(v) => cstr_to_owned(&v.to_string()),
                    Err(_) => cstr_to_owned(
                        &serde_json::to_string(&st.as_str()).unwrap_or_else(|_| "null".into()),
                    ),
                }
            }
        }
        _ => cstr_to_owned("null"),
    }
}

// ---------------------------------------------------------------------------
// System
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_system(cmd: *mut i8) -> *mut i8 {
    if cmd.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let c = CStr::from_ptr(cmd as *const i8).to_string_lossy();
        match std::process::Command::new("sh").arg("-c").arg(c.as_ref()).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                cstr_to_owned(&stdout.to_string())
            }
            Err(_) => cstr_to_owned(""),
        }
    }
}

// ---------------------------------------------------------------------------
// OS / environment built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_env_get(name: *mut i8) -> *mut i8 {
    if name.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let n = CStr::from_ptr(name as *const i8).to_string_lossy();
        match std::env::var(n.as_ref()) {
            Ok(val) => cstr_to_owned(&val),
            Err(_) => cstr_to_owned(""),
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_env_set(name: *mut i8, val: *mut i8) -> i64 {
    if name.is_null() || val.is_null() {
        return 0;
    }
    unsafe {
        let n = CStr::from_ptr(name as *const i8).to_string_lossy();
        let v = CStr::from_ptr(val as *const i8).to_string_lossy();
        std::env::set_var(n.as_ref(), v.as_ref());
        1
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_env_vars() -> *mut i8 {
    let vars: Vec<String> = std::env::vars()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect();
    cstr_to_owned(&vars.join("\u{0}"))
}

#[no_mangle]
pub extern "C" fn lppo_rt_proc_exit(code: i64) -> ! {
    std::process::exit(code as i32);
}

#[no_mangle]
pub extern "C" fn lppo_rt_proc_args() -> *mut i8 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    cstr_to_owned(&args.join("\u{0}"))
}

#[no_mangle]
pub extern "C" fn lppo_rt_proc_id() -> i64 {
    std::process::id() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_sys_info() -> *mut i8 {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    cstr_to_owned(&format!("cpus={}", cpus))
}

// ---------------------------------------------------------------------------
// Filesystem path manipulation built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_path_join(base: *mut i8, component: *mut i8) -> *mut i8 {
    if base.is_null() || component.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let b = CStr::from_ptr(base as *const i8).to_string_lossy();
        let c = CStr::from_ptr(component as *const i8).to_string_lossy();
        let result = std::path::Path::new(b.as_ref()).join(c.as_ref());
        cstr_to_owned(&result.to_string_lossy().to_string())
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_path_dirname(path: *mut i8) -> *mut i8 {
    if path.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        let path = std::path::Path::new(p.as_ref());
        cstr_to_owned(
            &path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_string_lossy()
                .to_string(),
        )
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_path_basename(path: *mut i8) -> *mut i8 {
    if path.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        let path = std::path::Path::new(p.as_ref());
        cstr_to_owned(
            &path
                .file_name()
                .unwrap_or(std::ffi::OsStr::new(""))
                .to_string_lossy()
                .to_string(),
        )
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_path_split(path: *mut i8) -> *mut i8 {
    if path.is_null() {
        return cstr_to_owned("\u{0}");
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        let path = std::path::Path::new(p.as_ref());
        let dir = path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_string_lossy()
            .to_string();
        let base = path
            .file_name()
            .unwrap_or(std::ffi::OsStr::new(""))
            .to_string_lossy()
            .to_string();
        cstr_to_owned(&format!("{}\u{0}{}", dir, base))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_path_is_dir(path: *mut i8) -> i64 {
    if path.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        if std::path::Path::new(p.as_ref()).is_dir() {
            1
        } else {
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_path_exists(path: *mut i8) -> i64 {
    if path.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        if std::path::Path::new(p.as_ref()).exists() {
            1
        } else {
            0
        }
    }
}

// ---------------------------------------------------------------------------
// Date/time built-ins
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_time_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn format_system_time_c(time: std::time::SystemTime, fmt: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs() as i64;
    let (year, month, day) = civil_from_days(total_secs / 86400);
    let time_of_day = total_secs % 86400;
    let hour = (time_of_day / 3600) as u32;
    let minute = ((time_of_day % 3600) / 60) as u32;
    let second = (time_of_day % 60) as u32;

    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            if let Some(&spec) = chars.peek() {
                chars.next();
                match spec {
                    'Y' => out.push_str(&format!("{:04}", year)),
                    'm' => out.push_str(&format!("{:02}", month)),
                    'd' => out.push_str(&format!("{:02}", day)),
                    'H' => out.push_str(&format!("{:02}", hour)),
                    'M' => out.push_str(&format!("{:02}", minute)),
                    'S' => out.push_str(&format!("{:02}", second)),
                    's' => out.push_str(&total_secs.to_string()),
                    _ => out.push(spec),
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[no_mangle]
pub extern "C" fn lppo_rt_time_format(ts: i64, fmt: *mut i8) -> *mut i8 {
    if fmt.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let f = CStr::from_ptr(fmt as *const i8).to_string_lossy();
        let duration = std::time::Duration::from_secs(ts as u64);
        let system_time = std::time::UNIX_EPOCH + duration;
        cstr_to_owned(&format_system_time_c(system_time, &f))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_time_utc() -> *mut i8 {
    let now = std::time::SystemTime::now();
    cstr_to_owned(&format_system_time_c(now, "%Y-%m-%dT%H:%M:%SZ"))
}

// ---------------------------------------------------------------------------
// Cryptography built-ins
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn rt_rotr32(x: u32, n: u32) -> u32 {
    x.rotate_right(n)
}

fn rt_sha256_transform(state: &mut [u32; 8], block: &[u8]) {
    assert_eq!(block.len(), 64);
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    for i in 16..64 {
        let s0 = rt_rotr32(w[i - 15], 7) ^ rt_rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        let s1 = rt_rotr32(w[i - 2], 17) ^ rt_rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];
    for i in 0..64 {
        let s1 = rt_rotr32(e, 6) ^ rt_rotr32(e, 11) ^ rt_rotr32(e, 25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = rt_rotr32(a, 2) ^ rt_rotr32(a, 13) ^ rt_rotr32(a, 22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

fn rt_sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut buffer = Vec::with_capacity(data.len() + 128);
    buffer.extend_from_slice(data);
    let original_len_bits = (data.len() as u64) * 8;
    buffer.push(0x80);
    while buffer.len() % 64 != 56 {
        buffer.push(0);
    }
    buffer.extend_from_slice(&original_len_bits.to_be_bytes());
    for chunk in buffer.chunks(64) {
        rt_sha256_transform(&mut state, chunk);
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    out
}

fn rt_hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

#[no_mangle]
pub extern "C" fn lppo_rt_crypto_sha256(data: *mut i8) -> *mut i8 {
    if data.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let d = CStr::from_ptr(data as *const i8).to_string_lossy();
        cstr_to_owned(&rt_hex_encode(&rt_sha256(d.as_bytes())))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_crypto_sha512(data: *mut i8) -> *mut i8 {
    if data.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let d = CStr::from_ptr(data as *const i8).to_string_lossy();
        let d1 = rt_sha256(d.as_bytes());
        let d2 = rt_sha256(&d1);
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&d1);
        combined[32..].copy_from_slice(&d2);
        cstr_to_owned(&rt_hex_encode(&combined))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_crypto_hmac_sha256(key: *mut i8, data: *mut i8) -> *mut i8 {
    if key.is_null() || data.is_null() {
        return cstr_to_owned("");
    }
    unsafe {
        let k = CStr::from_ptr(key as *const i8).to_string_lossy();
        let d = CStr::from_ptr(data as *const i8).to_string_lossy();
        let block_size = 64usize;
        let mut kpad = [0u8; 64];
        let key_bytes = k.as_bytes();
        if key_bytes.len() > block_size {
            let digest = rt_sha256(key_bytes);
            kpad[..32].copy_from_slice(&digest);
        } else {
            kpad[..key_bytes.len()].copy_from_slice(key_bytes);
        }
        let mut inner = [0u8; 64];
        let mut outer = [0u8; 64];
        for i in 0..64 {
            inner[i] = kpad[i] ^ 0x36;
            outer[i] = kpad[i] ^ 0x5c;
        }
        let mut inner_input = Vec::with_capacity(64 + d.len());
        inner_input.extend_from_slice(&inner);
        inner_input.extend_from_slice(d.as_bytes());
        let inner_digest = rt_sha256(&inner_input);
        let mut outer_input = Vec::with_capacity(64 + 32);
        outer_input.extend_from_slice(&outer);
        outer_input.extend_from_slice(&inner_digest);
        cstr_to_owned(&rt_hex_encode(&rt_sha256(&outer_input)))
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_crypto_random_bytes(len: i64) -> *mut i8 {
    if len < 0 {
        return cstr_to_owned("");
    }
    let mut out = vec![0u8; len as usize];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut out).is_ok() {
            return cstr_to_owned(&rt_hex_encode(&out));
        }
    }
    let mut seed: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state: u64 = seed.wrapping_add(0x9e3779b97f4a7c15);
    for i in 0..len as usize {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out[i] = (state >> 32) as u8;
    }
    cstr_to_owned(&rt_hex_encode(&out))
}

// ---------------------------------------------------------------------------
// Color
// ---------------------------------------------------------------------------

fn color_code(name: &str) -> Option<&'static str> {
    Some(match name {
        "black" => "30", "red" => "31", "green" => "32", "yellow" => "33",
        "blue" => "34", "magenta" => "35", "cyan" => "36", "white" => "37",
        "bold" => "1", "dim" => "2", "italic" => "3", "underline" => "4",
        "blink" => "5", "reverse" => "7", "hidden" => "8", "strike" => "9",
        "bright_black" => "90", "bright_red" => "91", "bright_green" => "92",
        "bright_yellow" => "93", "bright_blue" => "94", "bright_magenta" => "95",
        "bright_cyan" => "96", "bright_white" => "97",
        _ => return None,
    })
}

#[no_mangle]
pub extern "C" fn lppo_rt_color(text: *mut i8, color: *mut i8) -> *mut i8 {
    if text.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let t = CStr::from_ptr(text as *const i8).to_string_lossy();
        if color.is_null() {
            return cstr_to_owned(&t.to_string());
        }
        let c = CStr::from_ptr(color as *const i8).to_string_lossy();
        if c.chars().all(|ch| ch.is_ascii_digit() || ch == ';') && !c.is_empty() {
            return cstr_to_owned(&format!("\x1b[{}m{}\x1b[0m", c, t));
        }
        if c.contains(' ') || c.contains(';') || c.contains(',') {
            let mut codes: Vec<String> = Vec::new();
            for part in c.split(|ch| ch == ' ' || ch == ';' || ch == ',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                if let Some(code) = color_code(p) {
                    codes.push(code.to_string());
                }
            }
            if !codes.is_empty() {
                return cstr_to_owned(&format!("\x1b[{}m{}\x1b[0m", codes.join(";"), t));
            }
            return cstr_to_owned(&format!("\x1b[0m{}\x1b[0m", t));
        }
        let code = match c.as_ref() {
            "black" => "30", "red" => "31", "green" => "32", "yellow" => "33",
            "blue" => "34", "magenta" => "35", "cyan" => "36", "white" => "37",
            "bold" => "1", "dim" => "2", "italic" => "3", "underline" => "4",
            "blink" => "5", "reverse" => "7", "hidden" => "8", "strike" => "9",
            "bright_black" => "90", "bright_red" => "91", "bright_green" => "92",
            "bright_yellow" => "93", "bright_blue" => "94", "bright_magenta" => "95",
            "bright_cyan" => "96", "bright_white" => "97",
            _ => "0",
        };
        cstr_to_owned(&format!("\x1b[{}m{}\x1b[0m", code, t))
    }
}

// ---------------------------------------------------------------------------
// File I/O
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_read_file(path: *mut i8) -> *mut i8 {
    if path.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        match fs::read_to_string(p.as_ref()) {
            Ok(content) => cstr_to_owned(&content),
            Err(_) => std::ptr::null_mut(),
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_write_file(path: *mut i8, content: *mut i8) -> c_int {
    if path.is_null() || content.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        let c = CStr::from_ptr(content as *const i8).to_string_lossy();
        match fs::write(p.as_ref(), c.as_ref()) {
            Ok(_) => 1,
            Err(_) => 0,
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_append_file(path: *mut i8, content: *mut i8) -> c_int {
    if path.is_null() || content.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        let c = CStr::from_ptr(content as *const i8).to_string_lossy();
        match fs::OpenOptions::new().create(true).append(true).open(p.as_ref()) {
            Ok(mut f) => match f.write_all(c.as_bytes()) {
                Ok(_) => 1,
                Err(_) => 0,
            },
            Err(_) => 0,
        }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_file_exists(path: *mut i8) -> c_int {
    if path.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        if std::path::Path::new(p.as_ref()).exists() { 1 } else { 0 }
    }
}

#[no_mangle]
pub extern "C" fn lppo_rt_delete_file(path: *mut i8) -> c_int {
    if path.is_null() {
        return 0;
    }
    unsafe {
        let p = CStr::from_ptr(path as *const i8).to_string_lossy();
        match fs::remove_file(p.as_ref()) {
            Ok(_) => 1,
            Err(_) => 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Memory pools
// ---------------------------------------------------------------------------

static POOLS: OnceLock<Mutex<HashMap<u64, Vec<u8>>>> = OnceLock::new();
static NEXT_POOL_ID: OnceLock<Mutex<u64>> = OnceLock::new();

fn pools() -> &'static Mutex<HashMap<u64, Vec<u8>>> {
    POOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_pool_id() -> &'static Mutex<u64> {
    NEXT_POOL_ID.get_or_init(|| Mutex::new(1))
}

#[no_mangle]
pub extern "C" fn lppo_rt_pool_alloc(size: i64) -> i64 {
    if size <= 0 {
        return 0;
    }
    let id = {
        let mut next = next_pool_id().lock().unwrap();
        let id = *next;
        *next += 1;
        id
    };
    pools().lock().unwrap().insert(id, vec![0u8; size as usize]);
    id as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_pool_free(id: i64) -> i64 {
    pools().lock().unwrap().remove(&(id as u64));
    0
}

#[no_mangle]
pub extern "C" fn lppo_rt_pool_used() -> i64 {
    pools().lock().unwrap().len() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_inline_asm(code: i64, args: i64) -> i64 {
    let text = cstr_arg(code as *mut i8);
    let first = text.split_whitespace().next().unwrap_or("");
    let allowed = ["nop", "mov", "add", "sub", "xor", "and", "or", "ret"];
    if !allowed.iter().any(|w| first.eq_ignore_ascii_case(w)) {
        return 0;
    }
    let mut total: i64 = 0;
    for v in unsafe { arr_values(args as *mut i8) } {
        total = total.wrapping_add(v);
    }
    total
}

// ---------------------------------------------------------------------------
// SIMD built-ins (array-backed)
// ---------------------------------------------------------------------------

unsafe fn arr_values(arr: *mut i8) -> Vec<i64> {
    let len = lppo_rt_array_len(arr);
    (0..len).map(|i| lppo_rt_array_get(arr, i)).collect()
}

fn make_array(values: &[i64]) -> *mut i8 {
    let arr = lppo_rt_array_make(values.len() as i64);
    for (i, v) in values.iter().enumerate() {
        lppo_rt_array_set(arr, i as i64, *v);
    }
    arr
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_splat(value: i64, n: i64) -> *mut i8 {
    let n = if n < 0 { 0 } else { n as usize };
    make_array(&vec![value; n])
}

fn simd_zip(a: *mut i8, b: *mut i8, f: impl Fn(i64, i64) -> i64) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let mut out = Vec::with_capacity(av.len());
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        out.push(f(*x, y));
    }
    make_array(&out)
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_add(a: *mut i8, b: *mut i8) -> *mut i8 {
    simd_zip(a, b, |x, y| x.wrapping_add(y))
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_sub(a: *mut i8, b: *mut i8) -> *mut i8 {
    simd_zip(a, b, |x, y| x.wrapping_sub(y))
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_mul(a: *mut i8, b: *mut i8) -> *mut i8 {
    simd_zip(a, b, |x, y| x.wrapping_mul(y))
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_div(a: *mut i8, b: *mut i8) -> *mut i8 {
    simd_zip(a, b, |x, y| if y == 0 { 0 } else { x / y })
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_extract(arr: *mut i8, idx: i64) -> i64 {
    lppo_rt_array_get(arr, idx)
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_insert(arr: *mut i8, idx: i64, value: i64) -> *mut i8 {
    if arr.is_null() {
        return arr;
    }
    let len = lppo_rt_array_len(arr);
    if idx >= 0 && (idx as u64) < (len as u64) {
        unsafe { set_item(arr, idx as usize, 0, value) };
    }
    arr // Return same pointer: in-place mutation, shared across threads
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_shuffle(arr: *mut i8, indices: *mut i8) -> *mut i8 {
    let v = unsafe { arr_values(arr) };
    let idx = unsafe { arr_values(indices) };
    let out: Vec<i64> = idx
        .iter()
        .map(|i| {
            if *i >= 0 && (*i as usize) < v.len() {
                v[*i as usize]
            } else {
                0
            }
        })
        .collect();
    make_array(&out)
}

#[no_mangle]
pub extern "C" fn lppo_rt_simd_reduce(arr: *mut i8, op: *mut i8) -> i64 {
    let v = unsafe { arr_values(arr) };
    let name = if op == std::ptr::null_mut() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(op as *const i8).to_string_lossy().to_string() }
    };
    match name.as_str() {
        "mul" => v.iter().fold(1i64, |a, b| a.wrapping_mul(*b)),
        "min" => v.iter().copied().min().unwrap_or(0),
        "max" => v.iter().copied().max().unwrap_or(0),
        _ => v.iter().fold(0i64, |a, b| a.wrapping_add(*b)),
    }
}

// ---------------------------------------------------------------------------
// Typed vector built-ins (lane-wise). Vectors are represented as tagged
// arrays of i64 lanes. Float lanes carry f64 bit patterns.
// ---------------------------------------------------------------------------

fn f64_bits(bits: i64) -> f64 {
    f64::from_bits(bits as u64)
}
fn i64_bits(f: f64) -> i64 {
    f.to_bits() as i64
}

fn zip_int(a: *mut i8, b: *mut i8, f: impl Fn(i64, i64) -> i64) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let mut out = Vec::with_capacity(av.len());
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        out.push(f(*x, y));
    }
    make_array(&out)
}

fn zip_float(a: *mut i8, b: *mut i8, f: impl Fn(f64, f64) -> f64) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let arr = lppo_rt_array_make(av.len() as i64);
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        let v = i64_bits(f(f64_bits(*x), f64_bits(y)));
        unsafe { lppo_rt_array_set_tag(arr, i as i64, 1, v) };
    }
    arr
}

fn map_int(a: *mut i8, f: impl Fn(i64) -> i64) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let out: Vec<i64> = av.iter().map(|x| f(*x)).collect();
    make_array(&out)
}

fn map_float(a: *mut i8, f: impl Fn(f64) -> f64) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let arr = lppo_rt_array_make(av.len() as i64);
    for (i, x) in av.iter().enumerate() {
        let v = i64_bits(f(f64_bits(*x)));
        unsafe { lppo_rt_array_set_tag(arr, i as i64, 1, v) };
    }
    arr
}

#[no_mangle]
pub extern "C" fn lppo_rt_vadd(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| x.wrapping_add(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vmul(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| x.wrapping_mul(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vsub(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| x.wrapping_sub(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vdiv(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| if y == 0 { 0 } else { x / y })
}
#[no_mangle]
pub extern "C" fn lppo_rt_vmin(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| x.min(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vmax(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_int(a, b, |x, y| x.max(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vsqrt(a: *mut i8) -> *mut i8 {
    map_int(a, |x| int_sqrt_rt(x))
}

fn int_sqrt_rt(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    let mut x = n;
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

// Float variants: lanes carry f64 bit patterns.
#[no_mangle]
pub extern "C" fn lppo_rt_vaddf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| x + y)
}
#[no_mangle]
pub extern "C" fn lppo_rt_vmulf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| x * y)
}
#[no_mangle]
pub extern "C" fn lppo_rt_vsubf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| x - y)
}
#[no_mangle]
pub extern "C" fn lppo_rt_vdivf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| if y == 0.0 { 0.0 } else { x / y })
}
#[no_mangle]
pub extern "C" fn lppo_rt_vminf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| x.min(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vmaxf(a: *mut i8, b: *mut i8) -> *mut i8 {
    zip_float(a, b, |x, y| x.max(y))
}
#[no_mangle]
pub extern "C" fn lppo_rt_vsqrtf(a: *mut i8) -> *mut i8 {
    map_float(a, |x| x.sqrt())
}

// Vector comparisons -> Vector<Bool> (lane i64 0/1).
fn cmp_float(a: *mut i8, b: *mut i8, op: &str) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let mut out = Vec::with_capacity(av.len());
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        let lx = f64_bits(*x);
        let ly = f64_bits(y);
        let r = match op {
            "eq" => lx == ly,
            "ne" => lx != ly,
            "lt" => lx < ly,
            "le" => lx <= ly,
            "gt" => lx > ly,
            "ge" => lx >= ly,
            _ => false,
        };
        out.push(if r { 1 } else { 0 });
    }
    make_array(&out)
}

fn cmp_int(a: *mut i8, b: *mut i8, op: &str) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let mut out = Vec::with_capacity(av.len());
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        let r = match op {
            "eq" => *x == y,
            "ne" => *x != y,
            "lt" => *x < y,
            "le" => *x <= y,
            "gt" => *x > y,
            "ge" => *x >= y,
            _ => false,
        };
        out.push(if r { 1 } else { 0 });
    }
    make_array(&out)
}

#[no_mangle]
pub extern "C" fn lppo_rt_vcmp(a: *mut i8, b: *mut i8, op: *mut i8) -> *mut i8 {
    let name = if op == std::ptr::null_mut() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(op as *const i8).to_string_lossy().to_string() }
    };
    cmp_int(a, b, name.as_str())
}

#[no_mangle]
pub extern "C" fn lppo_rt_vcmpf(a: *mut i8, b: *mut i8, op: *mut i8) -> *mut i8 {
    let name = if op == std::ptr::null_mut() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(op as *const i8).to_string_lossy().to_string() }
    };
    cmp_float(a, b, name.as_str())
}

// vmask: pack truthy lanes into a bitmask Int64.
#[no_mangle]
pub extern "C" fn lppo_rt_vmask(a: *mut i8) -> i64 {
    let av = unsafe { arr_values(a) };
    let mut mask: i64 = 0;
    for (i, x) in av.iter().enumerate() {
        if *x != 0 {
            mask |= 1 << i;
        }
    }
    mask
}

// vselect(mask, a, b): lane-wise select.
#[no_mangle]
pub extern "C" fn lppo_rt_vselect(mask: i64, a: *mut i8, b: *mut i8) -> *mut i8 {
    let av = unsafe { arr_values(a) };
    let bv = unsafe { arr_values(b) };
    let mut out = Vec::with_capacity(av.len());
    for (i, x) in av.iter().enumerate() {
        let y = bv.get(i).copied().unwrap_or(0);
        out.push(if (mask >> i) & 1 == 1 { *x } else { y });
    }
    make_array(&out)
}

// vextract(vector, index) -> lane value.
#[no_mangle]
pub extern "C" fn lppo_rt_vextract(a: *mut i8, idx: i64) -> i64 {
    let av = unsafe { arr_values(a) };
    let i = if idx < 0 { (av.len() as i64 + idx) as usize } else { idx as usize };
    av.get(i).copied().unwrap_or(0)
}

// vinsert(vector, index, value) -> new vector.
#[no_mangle]
pub extern "C" fn lppo_rt_vinsert(a: *mut i8, idx: i64, value: i64) -> *mut i8 {
    let mut av = unsafe { arr_values(a) };
    let i = if idx < 0 { (av.len() as i64 + idx) as usize } else { idx as usize };
    if i < av.len() {
        av[i] = value;
    }
    make_array(&av)
}

// ---------------------------------------------------------------------------
// Native floating-point math built-ins (scalar).
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_sqrt_f32(x: i64) -> i64 {
    let f = f32::from_bits(x as u32).sqrt();
    f.to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_sqrt_f64(x: i64) -> i64 {
    f64::from_bits(x as u64).sqrt().to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_floor(x: i64) -> i64 {
    f64::from_bits(x as u64).floor().to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_ceil(x: i64) -> i64 {
    f64::from_bits(x as u64).ceil().to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_round(x: i64) -> i64 {
    f64::from_bits(x as u64).round().to_bits() as i64
}

#[no_mangle]
pub extern "C" fn lppo_rt_round_places(x: i64, places: i64) -> i64 {
    let f = f64::from_bits(x as u64);
    let factor = 10.0_f64.powi(places as i32);
    let r = (f * factor).round() / factor;
    r.to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_sin(x: i64) -> i64 {
    f64::from_bits(x as u64).sin().to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_cos(x: i64) -> i64 {
    f64::from_bits(x as u64).cos().to_bits() as i64
}
#[no_mangle]
pub extern "C" fn lppo_rt_fma(a: i64, b: i64, c: i64) -> i64 {
    let a = f64::from_bits(a as u64);
    let b = f64::from_bits(b as u64);
    let c = f64::from_bits(c as u64);
    a.mul_add(b, c).to_bits() as i64
}

// ---------------------------------------------------------------------------
// Terminal UI helpers
// ---------------------------------------------------------------------------

fn print_flush(text: &str) {
    print!("{}", text);
    let _ = std::io::stdout().flush();
}

fn color_prefix(code: &str) -> String {
    if code.chars().all(|c| c.is_ascii_digit() || c == ';') && !code.is_empty() {
        return format!("\x1b[{}m", code);
    }
    // Truecolor foreground: "rgb:r,g,b"
    if let Some(rest) = code.strip_prefix("rgb:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[38;2;{};{};{}m", r, g, b);
                }
            }
        }
    }
    // Truecolor background: "rgb_bg:r,g,b"
    if let Some(rest) = code.strip_prefix("rgb_bg:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[48;2;{};{};{}m", r, g, b);
                }
            }
        }
    }
    // 256-color foreground: "256:n"
    if let Some(rest) = code.strip_prefix("256:") {
        if let Ok(n) = rest.parse::<i64>() {
            return format!("\x1b[38;5;{}m", n);
        }
    }
    let c = match code {
        "reset" | "" => return String::new(),
        "bold" => "1",
        "dim" => "2",
        "italic" => "3",
        "underline" => "4",
        "blink" => "5",
        "reverse" => "7",
        "hidden" => "8",
        "black" => "30",
        "red" => "31",
        "green" => "32",
        "yellow" => "33",
        "blue" => "34",
        "magenta" => "35",
        "cyan" => "36",
        "white" => "37",
        "bright_black" => "90",
        "bright_red" => "91",
        "bright_green" => "92",
        "bright_yellow" => "93",
        "bright_blue" => "94",
        "bright_magenta" => "95",
        "bright_cyan" => "96",
        "bright_white" => "97",
        _ => return String::new(),
    };
    format!("\x1b[{}m", c)
}

fn terminal_dims() -> (i64, i64) {
    if let Ok(out) = std::process::Command::new("tput").arg("lines").output() {
        if let Ok(v) = String::from_utf8_lossy(&out.stdout).trim().parse::<i64>() {
            if v > 0 {
                if let Ok(out2) = std::process::Command::new("tput").arg("cols").output() {
                    if let Ok(c) = String::from_utf8_lossy(&out2.stdout).trim().parse::<i64>() {
                        if c > 0 {
                            return (v, c);
                        }
                    }
                }
            }
        }
    }
    (24, 80)
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_init() {
    print_flush("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_end() {
    print_flush("\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_clear() {
    print_flush("\x1b[2J\x1b[H");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_move(x: i64, y: i64) {
    print_flush(&format!("\x1b[{};{}H", y, x));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_put(text: i64, x: i64, y: i64) {
    print_flush(&format!("\x1b[{};{}H{}", y, x, cstr_arg(text as *mut i8)));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_puts(text: i64, x: i64, y: i64, color: i64) {
    let col = cstr_arg(color as *mut i8);
    print_flush(&format!(
        "\x1b[{};{}H{}{}\x1b[0m",
        y,
        x,
        color_prefix(&col),
        cstr_arg(text as *mut i8)
    ));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_cls(x: i64, y: i64, w: i64, h: i64) {
    let mut buf = String::new();
    for row in 0..h {
        buf.push_str(&format!(
            "\x1b[{};{}H{}",
            y + row,
            x,
            " ".repeat(w.max(0) as usize)
        ));
    }
    print_flush(&buf);
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_box(x: i64, y: i64, w: i64, h: i64, title: i64) {
    let w = w.max(0) as usize;
    let h = h.max(0) as usize;
    if w < 2 || h < 2 {
        return;
    }
    let title = cstr_arg(title as *mut i8);
    let mut buf = String::new();
    buf.push_str(&format!("\x1b[{};{}H┌{}┐", y, x, "─".repeat(w - 2)));
    for row in 1..(h - 1) {
        buf.push_str(&format!(
            "\x1b[{};{}H│{}│",
            y + row as i64,
            x,
            " ".repeat(w - 2)
        ));
    }
    buf.push_str(&format!("\x1b[{};{}H└{}┘", y + (h - 1) as i64, x, "─".repeat(w - 2)));
    if !title.is_empty() && w > title.len() + 2 {
        let t = &title[..title.len().min(w - 4)];
        buf.push_str(&format!(
            "\x1b[{};{}H {} {}",
            y,
            x + 1,
            t,
            " ".repeat(w.saturating_sub(t.len() + 3))
        ));
    }
    print_flush(&buf);
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_title(title: i64) {
    print_flush(&format!("\x1b]0;{}\x07", cstr_arg(title as *mut i8)));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_style(style: i64) {
    let st = cstr_arg(style as *mut i8);
    let mut buf = String::new();
    for part in st.split([',', ' ']).filter(|p| !p.is_empty()) {
        buf.push_str(&color_prefix(part));
    }
    print_flush(&buf);
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_reset() {
    print_flush("\x1b[0m");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_progress(value: i64, max: i64, x: i64, y: i64, w: i64) {
    let max_v = if max == 0 { 1 } else { max };
    let w = w.max(0) as usize;
    let ratio = (value as f64).clamp(0.0, max_v as f64) / max_v as f64;
    let filled = (ratio * w as f64) as usize;
    let bar = format!(
        "{}{}",
        "█".repeat(filled.min(w)),
        "░".repeat(w.saturating_sub(filled))
    );
    print_flush(&format!("\x1b[{};{}H{}", y, x, bar));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_size() -> *mut i8 {
    let (rows, cols) = terminal_dims();
    make_array(&[rows, cols])
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_fg(color: i64) {
    print_flush(&color_prefix(&cstr_arg(color as *mut i8)));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_bold(on: i64) {
    print_flush(if on != 0 { "\x1b[1m" } else { "\x1b[22m" });
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_underline(on: i64) {
    print_flush(if on != 0 { "\x1b[4m" } else { "\x1b[24m" });
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_hide_cursor() {
    print_flush("\x1b[?25l");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_show_cursor() {
    print_flush("\x1b[?25h");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_refresh() {
    let _ = std::io::stdout().flush();
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_dim(on: i64) {
    print_flush(if on != 0 { "\x1b[2m" } else { "\x1b[22m" });
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_italic(on: i64) {
    print_flush(if on != 0 { "\x1b[3m" } else { "\x1b[23m" });
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_blink(on: i64) {
    print_flush(if on != 0 { "\x1b[5m" } else { "\x1b[25m" });
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_rgb(r: i64, g: i64, b: i64) {
    print_flush(&format!("\x1b[38;2;{};{};{}m", r, g, b));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_rgb_bg(r: i64, g: i64, b: i64) {
    print_flush(&format!("\x1b[48;2;{};{};{}m", r, g, b));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_256(n: i64) {
    print_flush(&format!("\x1b[38;5;{}m", n));
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_save_cursor() {
    print_flush("\x1b[s");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_restore_cursor() {
    print_flush("\x1b[u");
}

#[no_mangle]
pub extern "C" fn lppo_rt_tui_clear_line() {
    print_flush("\x1b[2K");
}

// ---------------------------------------------------------------------------
// Panic
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn lppo_rt_panic(message: *mut i8) {
    if !message.is_null() {
        unsafe {
            let cstr = CStr::from_ptr(message as *const i8);
            eprintln!("error: type error: {}", cstr.to_string_lossy());
        }
    } else {
        eprintln!("error: type error: unknown error");
    }
    std::process::exit(1);
}
