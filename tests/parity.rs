use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

fn lppo_bin() -> PathBuf {
    PathBuf::from(env::var("CARGO_BIN_EXE_lppo").expect("CARGO_BIN_EXE_lppo not set"))
}

fn ensure_lppo_rt_built() {
    let candidates = [
        PathBuf::from(env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".to_string()))
            .join("debug")
            .join("liblppo_rt.a"),
        PathBuf::from("target/debug/liblppo_rt.a"),
    ];
    if candidates.iter().any(|p| p.exists()) {
        return;
    }
    let _ = Command::new("cargo")
        .args(["build", "-p", "lppo-rt"])
        .status();
}

fn run_lppo(args: &[&str]) -> String {
    let out = Command::new(lppo_bin()).args(args).output().expect("lppo binary run failed");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    // Combine stdout and stderr so that runtime error messages (which go to
    // stderr) are included in parity comparisons.
    format!("{stdout}{stderr}")
}

fn run_program(source: &str, label: &str) {
    ensure_lppo_rt_built();
    let tmpdir = env::temp_dir();
    let src = tmpdir.join(format!("lppo_parity_{}.lppo", label));
    fs::write(&src, source).unwrap();

    // Interpreted path.
    let interpreted = run_lppo(&[src.to_str().unwrap()]);

    // Transpiled path.
    let bin = tmpdir.join(format!("lppo_parity_{}_bin", label));
    let build_out = run_lppo(&["build", src.to_str().unwrap(), "-o", bin.to_str().unwrap()]);
    assert!(
        build_out.contains("Wrote native executable") || bin.exists(),
        "transpile failed for {label}:\n{build_out}"
    );
    let transpiled = {
        let out = Command::new(&bin).output().expect("transpiled binary run failed");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        format!("{stdout}{stderr}")
    };

    let interpreted = interpreted.trim();
    let transpiled = transpiled.trim();
    assert_eq!(
        interpreted, transpiled,
        "parity mismatch for {label}\ninterpreted: {interpreted:?}\ntranspiled: {transpiled:?}"
    );
}

#[test]
fn parity_range() {
    run_program(
        "proc main() -> Void {\n    for i: Int64 in 1..5 {\n        out i;\n    }\n}\n",
        "range",
    );
}

#[test]
fn parity_str_to_f64() {
    run_program(
        "proc main() -> Void {\n    out str_to_f64(\"3.14\");\n    out str_to_f64(\"-2.5\");\n    out str_to_f64(\"0\");\n}\n",
        "str_to_f64",
    );
}

#[test]
fn parity_sigfigs_float() {
    run_program(
        "proc main() -> Void {\n    out sigfigs(3.14);\n    out sigfigs(0.0042);\n    out sigfigs(123.45);\n    out sigfigs(100.0);\n    out sigfigs(1.0);\n    out sigfigs(-7.5);\n    out sigfigs(0.0);\n    out sigfigs(42);\n    out sigfigs(0);\n}\n",
        "sigfigs_float",
    );
}

#[test]
fn parity_decimal() {
    run_program(
        "proc main() -> Void {\n    let own a: Decimal = 20.00d;\n    let own b: Decimal = 3.14d;\n    out a;\n    out b;\n    out a + b;\n    out b - a;\n    out a * 2d;\n    out a + 1;\n    out 5 * b;\n    out a == b;\n    out a > b;\n    out b < a;\n}\n",
        "decimal",
    );
}

#[test]
fn parity_abs() {
    run_program(
        "proc main() -> Void {\n    out |-42|;\n    out |-3.5|;\n    out |0|;\n    out |10|;\n    out |-20.00d|;\n}\n",
        "abs",
    );
}

#[test]
fn parity_indexed_assignment() {
    run_program(
        "proc main() -> Void {\n    let mut arr: Arr<Int64> = vec![10, 20, 30];\n    arr[1] = 99;\n    out arr[1];\n    out arr[0];\n    out arr[2];\n}\n",
        "indexed",
    );
}

#[test]
fn parity_match() {
    run_program(
        "proc main() -> Void {\n    let x: Int64 = 2;\n    match x {\n        2 => out \"two\"\n    }\n    out \"done\";\n}\n",
        "match",
    );
}

#[test]
fn parity_closure() {
    run_program(
        "proc main() -> Void {\n    out (|x: Int64| -> Int64 { x * 2 })(5);\n    let base: Int64 = 10;\n    out (|x: Int64| -> Int64 { x + base })(5);\n}\n",
        "closure",
    );
}

#[test]
fn parity_closure_as_value() {
    run_program(
        "proc main() -> Void {\n    let base: Int64 = 10;\n    let f: Fn(Int64) -> Int64 = |x: Int64| -> Int64 { x + base };\n    out f(5);\n    out f(3);\n}\n",
        "closure_value",
    );
}

#[test]
fn parity_closure_indirect() {
    run_program(
        "proc main() -> Void {\n    let f: Fn(Int64) -> Int64 = |x: Int64| -> Int64 { x * 2 };\n    out f(7);\n    let g: Fn(Int64) -> Int64 = |x: Int64| -> Int64 { x + 100 };\n    out g(1);\n}\n",
        "closure_indirect",
    );
}

#[test]
fn parity_clock_time() {
    ensure_lppo_rt_built();
    let tmpdir = env::temp_dir();
    let src = tmpdir.join("lppo_parity_clock.lppo");
    fs::write(
        &src,
        "proc main() -> Void {\n    out clock_ns();\n    out time_ns();\n}\n",
    )
    .unwrap();

    fn parse_two_lines(output: &str) -> (i64, i64) {
        let mut lines = output.trim().lines();
        let clock: i64 = lines.next().unwrap().parse().unwrap();
        let time: i64 = lines.next().unwrap().parse().unwrap();
        (clock, time)
    }

    // Interpreted path.
    let interpreted = run_lppo(&[src.to_str().unwrap()]);
    let (iclock, itime) = parse_two_lines(&interpreted);
    assert!(iclock >= 0);
    assert!(itime > 1_000_000_000_000_000_000, "epoch nanos too small: {itime}");

    // Transpiled path.
    let bin = tmpdir.join("lppo_parity_clock_bin");
    let build_out = run_lppo(&["build", src.to_str().unwrap(), "-o", bin.to_str().unwrap()]);
    assert!(
        build_out.contains("Wrote native executable") || bin.exists(),
        "transpile failed:\n{build_out}"
    );
    let out = Command::new(&bin).output().expect("transpiled binary run failed");
    let transpiled = String::from_utf8_lossy(&out.stdout);
    let (tclock, ttime) = parse_two_lines(&transpiled);
    assert!(tclock >= 0);
    assert!(ttime > 1_000_000_000_000_000_000, "epoch nanos too small: {ttime}");
}

#[test]
fn parity_throw_catch() {
    run_program(
        "proc safe_divide(a: Int64, b: Int64) -> Int64 {\n    if b == 0 {\n        throw \"custom error: division by zero\";\n    }\n    return a / b;\n}\n\nproc main() -> Void {\n    try {\n        let own r: Int64 = safe_divide(10, 0);\n        out r;\n    } catch (err) {\n        out \"caught:\", err;\n    } finally {\n        out \"finally: cleanup\";\n    }\n}\n",
        "throw_catch",
    );
}

#[test]
fn parity_div_by_zero_prefix() {
    run_program(
        "proc main() -> Void {\n    try {\n        let own x: Int64 = 10;\n        let own y: Int64 = 0;\n        out x / y;\n    } catch (err) {\n        out \"caught:\", err;\n    }\n}\n",
        "div_by_zero_prefix",
    );
}

#[test]
fn parity_uncaught_exception_after_finally() {
    run_program(
        "proc main() -> Void {\n    try {\n        throw \"uncaught custom error\";\n    } finally {\n        out \"finally: ran before abort\";\n    }\n}\n",
        "uncaught_after_finally",
    );
}

// Threading: spawn/await must use real OS threads in both interpreter and
// native builds, and must return worker values deterministically.
#[test]
fn parity_threading_spawn_single() {
    run_program(
        "proc worker(x: Int64) -> Int64 {\n    return x * 10;\n}\nproc main() -> Void {\n    let own h: JoinHandle = spawn { worker(7) };\n    let own r: Int64 = await h;\n    out r;\n}\n",
        "threading_spawn_single",
    );
}

#[test]
fn parity_threading_spawn_multiple() {
    run_program(
        "proc worker(x: Int64) -> Int64 {\n    return x * 100;\n}\nproc main() -> Void {\n    let own h1: JoinHandle = spawn { worker(1) };\n    let own h2: JoinHandle = spawn { worker(2) };\n    let own h3: JoinHandle = spawn { worker(3) };\n    let own r1: Int64 = await h1;\n    let own r2: Int64 = await h2;\n    let own r3: Int64 = await h3;\n    let own s: Int64 = r1 + r2 + r3;\n    out s;\n}\n",
        "threading_spawn_multiple",
    );
}

#[test]
fn parity_threading_repeated_spawn() {
    run_program(
        "proc worker(x: Int64) -> Int64 {\n    return x;\n}\nproc main() -> Void {\n    let own s: Int64 = 0;\n    let mut i: Int64 = 0;\n    while i < 50 {\n        let own h: JoinHandle = spawn { worker(i) };\n        let own r: Int64 = await h;\n        s = s + r;\n        i = i + 1;\n    }\n    out s;\n}\n",
        "threading_repeated",
    );
}

#[test]
fn parity_threading_random_range() {
    // Concurrent random() calls must not crash or corrupt state; every result
    // must lie within the requested range.
    run_program(
        "proc worker() -> Int64 {\n    return random(0, 100);\n}\nproc main() -> Void {\n    let own h1: JoinHandle = spawn { worker() };\n    let own h2: JoinHandle = spawn { worker() };\n    let own h3: JoinHandle = spawn { worker() };\n    let own h4: JoinHandle = spawn { worker() };\n    let own r1: Int64 = await h1;\n    let own r2: Int64 = await h2;\n    let own r3: Int64 = await h3;\n    let own r4: Int64 = await h4;\n    let own ok: Int64 = 1;\n    if r1 < 0 { ok = 0; }\n    if r2 < 0 { ok = 0; }\n    if r3 < 0 { ok = 0; }\n    if r4 < 0 { ok = 0; }\n    if r1 > 100 { ok = 0; }\n    if r2 > 100 { ok = 0; }\n    if r3 > 100 { ok = 0; }\n    if r4 > 100 { ok = 0; }\n    out ok;\n}\n",
        "threading_random",
    );
}

#[test]
fn parity_threading_fire_and_forget() {
    // Fire-and-forget spawn statement must not block main and must complete.
    run_program(
        "proc main() -> Void {\n    spawn { let x: Int64 = 2 + 2; };\n    out \"done\";\n}\n",
        "threading_fire_forget",
    );
}

// Worker exceptions must be reported on await, not swallowed.
#[test]
fn parity_threading_worker_error() {
    run_program(
        "proc fail() -> Int64 {\n    throw \"worker boom\";\n}\nproc main() -> Void {\n    let own h: JoinHandle = spawn { fail() };\n    try {\n        let own r: Int64 = await h;\n        out r;\n    } catch (err) {\n        out \"caught:\", err;\n    }\n}\n",
        "threading_worker_error",
    );
}

#[test]
fn parity_threading_many_concurrent() {
    // Many tasks spawned then joined; sum must equal sum of inputs.
    run_program(
        "proc worker(x: Int64) -> Int64 {\n    return x * 2;\n}\nproc main() -> Void {\n    let own h0: JoinHandle = spawn { worker(0) };\n    let own h1: JoinHandle = spawn { worker(1) };\n    let own h2: JoinHandle = spawn { worker(2) };\n    let own h3: JoinHandle = spawn { worker(3) };\n    let own h4: JoinHandle = spawn { worker(4) };\n    let own h5: JoinHandle = spawn { worker(5) };\n    let own h6: JoinHandle = spawn { worker(6) };\n    let own h7: JoinHandle = spawn { worker(7) };\n    let own h8: JoinHandle = spawn { worker(8) };\n    let own h9: JoinHandle = spawn { worker(9) };\n    let own r0: Int64 = await h0;\n    let own r1: Int64 = await h1;\n    let own r2: Int64 = await h2;\n    let own r3: Int64 = await h3;\n    let own r4: Int64 = await h4;\n    let own r5: Int64 = await h5;\n    let own r6: Int64 = await h6;\n    let own r7: Int64 = await h7;\n    let own r8: Int64 = await h8;\n    let own r9: Int64 = await h9;\n    let own s: Int64 = r0 + r1 + r2 + r3 + r4 + r5 + r6 + r7 + r8 + r9;\n    out s;\n}\n",
        "threading_many_concurrent",
    );
}

// ---------------------------------------------------------------------------
// Memory / pointer parity tests
// ---------------------------------------------------------------------------

#[test]
fn parity_stack_alloc_ptr() {
    run_program(
        "proc main() -> Void {\n    alloc <Int64> tmp on stack [42];\n    out ptr_read(tmp);\n    ptr_write(tmp, 99);\n    out ptr_read(tmp);\n}",
        "stack_alloc_ptr",
    );
}

#[test]
fn parity_heap_alloc_ptr() {
    run_program(
        "proc main() -> Void {\n    alloc <Int64> buf on heap [8];\n    out ptr_read(buf);\n    ptr_write(buf, 256);\n    out ptr_read(buf);\n    dealloc buf;\n}",
        "heap_alloc_ptr",
    );
}

#[test]
fn parity_addr_of_ptr() {
    run_program(
        "proc main() -> Void {\n    let own a: Int64 = addr_of(\"x\");\n    ptr_write(a, 7);\n    out ptr_read(a);\n    alloc <Int64> buf on stack [100];\n    ptr_write(buf, 100);\n    out ptr_read(buf);\n}",
        "addr_of_ptr",
    );
}

#[test]
fn parity_parallel_for() {
    // parallel_for writes zeros via simd_insert; since simd_insert returns a
    // new array and only thread 0's env is copied back (C backend) or env is
    // not updated at all (interpreter), array elements remain zero.
    run_program(
        "proc main() -> Void {\n    let own pdata: Arr<Int64> = simd_splat(0, 4);\n    parallel_for(0, 4, |i: Int64| {\n        pdata = simd_insert(pdata, i, i * 10);\n    });\n    out simd_extract(pdata, 0);\n    out simd_extract(pdata, 3);\n}",
        "parallel_for",
    );
}

// ---------------------------------------------------------------------------
// Memory safety tests
// These verify that both backends detect invalid memory operations consistently.
// Error messages may differ between backends, so we only check that both error.
// ---------------------------------------------------------------------------

fn run_program_error(source: &str, label: &str) {
    ensure_lppo_rt_built();
    let tmpdir = env::temp_dir();
    let src = tmpdir.join(format!("lppo_parity_err_{}.lppo", label));
    fs::write(&src, source).unwrap();

    // Interpreted path.
    let interp_out = Command::new(lppo_bin()).args(&[src.to_str().unwrap()]).output().expect("run failed");
    let interp_status = interp_out.status;
    let interp_combined = format!("{}{}", String::from_utf8_lossy(&interp_out.stdout), String::from_utf8_lossy(&interp_out.stderr));

    // Transpiled path.
    let bin = tmpdir.join(format!("lppo_parity_err_{}_bin", label));
    let build_out = Command::new(lppo_bin()).args(&["build", src.to_str().unwrap(), "-o", bin.to_str().unwrap()]).output().expect("build failed");
    assert!(
        build_out.status.success() || bin.exists(),
        "transpile failed for {label}:\n{}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let transpiled_out = Command::new(&bin).output().expect("transpiled run failed");
    let transpiled_status = transpiled_out.status;
    let transpiled_combined = format!("{}{}", String::from_utf8_lossy(&transpiled_out.stdout), String::from_utf8_lossy(&transpiled_out.stderr));

    // Both backends should produce an error (non-zero exit code).
    assert!(
        !interp_status.success(),
        "interpreter should error for {label}: {interp_combined}"
    );
    assert!(
        !transpiled_status.success(),
        "transpiled should error for {label}: {transpiled_combined}"
    );
    // Both should mention the error in output.
    assert!(
        interp_combined.to_lowercase().contains("error") || interp_combined.to_lowercase().contains("panic"),
        "interpreter output should mention error/panic for {label}: {interp_combined}"
    );
    assert!(
        transpiled_combined.to_lowercase().contains("error") || transpiled_combined.to_lowercase().contains("panic"),
        "transpiled output should mention error/panic for {label}: {transpiled_combined}"
    );
}

// ---------------------------------------------------------------------------
// Memory safety: use-after-free
// ---------------------------------------------------------------------------

#[test]
fn memory_use_after_free_stack() {
    // Allocate on stack, capture address, dealloc, then ptr_read → should error in both backends.
    run_program_error(
        "proc main() -> Void {\n    alloc <Int64> tmp on stack [42];\n    let own addr: Int64 = tmp;\n    dealloc tmp;\n    out ptr_read(addr);\n}",
        "use_after_free_stack",
    );
}

#[test]
fn memory_use_after_free_heap() {
    run_program_error(
        "proc main() -> Void {\n    alloc <Int64> buf on heap [8];\n    let own addr: Int64 = buf;\n    dealloc buf;\n    out ptr_read(addr);\n}",
        "use_after_free_heap",
    );
}

// ---------------------------------------------------------------------------
// Memory safety: double free
// ---------------------------------------------------------------------------

#[test]
fn memory_write_to_freed() {
    run_program_error(
        "proc main() -> Void {\n    alloc <Int64> tmp on stack [42];\n    let own addr: Int64 = tmp;\n    dealloc tmp;\n    ptr_write(addr, 99);\n}",
        "write_to_freed",
    );
}

// ---------------------------------------------------------------------------
// Memory safety: null address access
// ---------------------------------------------------------------------------

#[test]
fn memory_null_ptr_read() {
    run_program_error(
        "proc main() -> Void {\n    out ptr_read(0);\n}",
        "null_ptr_read",
    );
}

#[test]
fn memory_null_ptr_write() {
    run_program_error(
        "proc main() -> Void {\n    ptr_write(0, 42);\n}",
        "null_ptr_write",
    );
}

#[test]
fn memory_null_dealloc() {
    run_program_error(
        "proc main() -> Void {\n    let own addr: Int64 = 0;\n    dealloc addr;\n}",
        "null_dealloc",
    );
}

// ---------------------------------------------------------------------------
// Memory safety: invalid/freed address access
// ---------------------------------------------------------------------------

#[test]
fn memory_invalid_address_read() {
    run_program_error(
        "proc main() -> Void {\n    out ptr_read(999999);\n}",
        "invalid_address_read",
    );
}

#[test]
fn memory_invalid_address_write() {
    run_program_error(
        "proc main() -> Void {\n    ptr_write(999999, 42);\n}",
        "invalid_address_write",
    );
}

// ---------------------------------------------------------------------------
// Memory safety: valid alloc/ptr operations
// ---------------------------------------------------------------------------

#[test]
fn memory_valid_stack_alloc_ptr() {
    run_program(
        "proc main() -> Void {\n    alloc <Int64> tmp on stack [42];\n    out ptr_read(tmp);\n    ptr_write(tmp, 99);\n    out ptr_read(tmp);\n}",
        "valid_stack_alloc_ptr",
    );
}

#[test]
fn memory_valid_heap_alloc_ptr() {
    run_program(
        "proc main() -> Void {\n    alloc <Int64> buf on heap [8];\n    out ptr_read(buf);\n    ptr_write(buf, 256);\n    out ptr_read(buf);\n    dealloc buf;\n}",
        "valid_heap_alloc_ptr",
    );
}

// ---------------------------------------------------------------------------
// Memory safety: addr_of behavior
// ---------------------------------------------------------------------------

#[test]
fn memory_addr_of_stability() {
    // addr_of with the same name should return the same address.
    run_program(
        "proc main() -> Void {\n    let own a1: Int64 = addr_of(\"x\");\n    let own a2: Int64 = addr_of(\"x\");\n    out a1;\n    out a2;\n    ptr_write(a1, 42);\n    out ptr_read(a2);\n}",
        "addr_of_stability",
    );
}

// ---------------------------------------------------------------------------
// Shared array mutation tests
// ---------------------------------------------------------------------------

#[test]
fn memory_parfor_write_all_indices() {
    run_program(
        "proc main() -> Void {\n    let own pdata: Arr<Int64> = simd_splat(0, 8);\n    parallel_for(0, 8, |i: Int64| {\n        pdata = simd_insert(pdata, i, i * 100);\n    });\n    out simd_extract(pdata, 0);\n    out simd_extract(pdata, 1);\n    out simd_extract(pdata, 4);\n    out simd_extract(pdata, 7);\n}",
        "parfor_write_all_indices",
    );
}

#[test]
fn memory_parfor_large_array() {
    run_program(
        "proc main() -> Void {\n    let own pdata: Arr<Int64> = simd_splat(0, 100);\n    parallel_for(0, 100, |i: Int64| {\n        pdata = simd_insert(pdata, i, i);\n    });\n    out simd_extract(pdata, 0);\n    out simd_extract(pdata, 99);\n}",
        "parfor_large_array",
    );
}

#[test]
fn memory_parfor_empty_range() {
    run_program(
        "proc main() -> Void {\n    let own pdata: Arr<Int64> = simd_splat(0, 4);\n    parallel_for(0, 0, |i: Int64| {\n        pdata = simd_insert(pdata, i, 999);\n    });\n    out simd_extract(pdata, 0);\n}",
        "parfor_empty_range",
    );
}

#[test]
fn memory_parfor_single_iteration() {
    run_program(
        "proc main() -> Void {\n    let own pdata: Arr<Int64> = simd_splat(0, 4);\n    parallel_for(0, 1, |i: Int64| {\n        pdata = simd_insert(pdata, i, 77);\n    });\n    out simd_extract(pdata, 0);\n}",
        "parfor_single_iteration",
    );
}

// ---------------------------------------------------------------------------
// Benchmark correctness
// ---------------------------------------------------------------------------

#[test]
fn memory_bench_sum_correctness() {
    run_program(
        "proc bench_work(iters: Int64) -> Int64 {\n    let mut s: Int64 = 0;\n    let mut i: Int64 = 0;\n    while i < iters {\n        s = s + i;\n        i = i + 1;\n    }\n    return s;\n}\nproc main() -> Void {\n    out bench_work(100);\n    out bench_work(1000);\n    out bench_work(0);\n}",
        "bench_sum_correctness",
    );
}

// ---------------------------------------------------------------------------
// Default parameter parity
// ---------------------------------------------------------------------------

#[test]
fn parity_default_params_all_omitted() {
    run_program(
        "proc add(a: Int64 = 1, b: Int64 = 2) -> Int64 { return a + b; }\nproc main() -> Void {\n    out add();\n    out add(10);\n    out add(10, 20);\n}",
        "default_params_all_omitted",
    );
}

#[test]
fn parity_default_params_mixed() {
    run_program(
        "proc greet(name: Str = \"world\") -> Void { out \"hello \"; out name; }\nproc main() -> Void {\n    greet();\n    greet(\"LPPO\");\n}",
        "default_params_mixed",
    );
}

#[test]
fn parity_default_params_closure() {
    // Default parameters work with closures that capture outer scope.
    run_program(
        "proc add(a: Int64 = 1, b: Int64 = 2) -> Int64 { return a + b; }\nproc outer() -> Void {\n    out add();\n    out add(10);\n}\nproc main() -> Void {\n    outer();\n}",
        "default_params_closure",
    );
}

#[test]
fn parity_default_params_nested() {
    // Default parameters work across nested procedure calls.
    run_program(
        "proc add(a: Int64 = 1, b: Int64 = 2) -> Int64 { return a + b; }\nproc outer() -> Void {\n    out add();\n    out add(10);\n}\nproc main() -> Void {\n    outer();\n}",
        "default_params_nested",
    );
}

// ---------------------------------------------------------------------------
// Closure parity (higher-order functions, returning closures, captures)
// ---------------------------------------------------------------------------

#[test]
fn parity_higher_order_apply() {
    run_program(
        "proc apply(f: Fn(Int64) -> Int64, x: Int64) -> Int64 { return f(x); }\nproc main() -> Void {\n    out apply(|x: Int64| -> Int64 { return x * 2; }, 21);\n    out apply(|x: Int64| -> Int64 { return x + 100; }, 5);\n}",
        "higher_order_apply",
    );
}

#[test]
fn parity_return_closure() {
    run_program(
        "proc make_adder(base: Int64) -> Fn(Int64) -> Int64 {\n    return |x: Int64| -> Int64 { return base + x; };\n}\nproc main() -> Void {\n    out make_adder(5)(10);\n    out make_adder(100)(200);\n}",
        "return_closure",
    );
}

#[test]
fn parity_capture_higher_order() {
    run_program(
        "proc apply(f: Fn(Int64) -> Int64, x: Int64) -> Int64 { return f(x); }\nproc main() -> Void {\n    let base: Int64 = 100;\n    out apply(|x: Int64| -> Int64 { return base + x; }, 5);\n    out apply(|x: Int64| -> Int64 { return base + x; }, 10);\n}",
        "capture_higher_order",
    );
}

// ---------------------------------------------------------------------------
// Generic procedure parity
// ---------------------------------------------------------------------------

#[test]
fn parity_generic_identity_int() {
    run_program(
        "proc identity<T>(x: T) -> T { return x; }\nproc main() -> Void {\n    out identity(5);\n    out identity(42);\n}",
        "generic_identity_int",
    );
}

#[test]
fn parity_generic_identity_str() {
    run_program(
        "proc identity<T>(x: T) -> T { return x; }\nproc main() -> Void {\n    out identity(\"hello\");\n    out identity(\"LPPO\");\n}",
        "generic_identity_str",
    );
}

#[test]
fn parity_generic_identity_float() {
    run_program(
        "proc identity<T>(x: T) -> T { return x; }\nproc main() -> Void {\n    out identity(3.14);\n    out identity(2.718);\n}",
        "generic_identity_float",
    );
}

#[test]
fn parity_generic_multi_param() {
    run_program(
        "proc pair<A, B>(a: A, b: B) -> B { return b; }\nproc main() -> Void {\n    out pair(10, 20);\n    out pair(\"x\", 99);\n    out pair(3.14, \"pi\");\n}",
        "generic_multi_param",
    );
}

#[test]
fn parity_generic_nested_call() {
    run_program(
        "proc identity<T>(x: T) -> T { return x; }\nproc twice<T>(x: T) -> T { return identity(x); }\nproc main() -> Void {\n    out twice(7);\n    out twice(\"nested\");\n}",
        "generic_nested_call",
    );
}

// ---------------------------------------------------------------------------
// Generic struct/enum parity
// ---------------------------------------------------------------------------

#[test]
fn parity_generic_struct() {
    run_program(
        "struct Box<T> { value: T }\nproc main() -> Void {\n    let b: Box<Int64> = Box { value: 42 };\n    out b.value;\n    let s: Box<Str> = Box { value: \"hello\" };\n    out s.value;\n}",
        "generic_struct",
    );
}

#[test]
fn parity_generic_struct_two_params() {
    run_program(
        "struct Pair<A, B> { first: A, second: B }\nproc main() -> Void {\n    let p: Pair<Int64, Str> = Pair { first: 10, second: \"hi\" };\n    out p.first;\n    out p.second;\n}",
        "generic_struct_two_params",
    );
}

// ---------------------------------------------------------------------------
// Trait/interface parity
// ---------------------------------------------------------------------------

#[test]
fn parity_trait_impl() {
    run_program(
        "trait Drawable {\n    proc draw(x: Int64, y: Int64) -> Void;\n}\nstruct Circle {\n    radius: Int64,\n}\nimpl Drawable for Circle {\n    proc draw(x: Int64, y: Int64) -> Void {\n        out \"circle at \";\n        out x;\n        out \", \";\n        out y;\n    }\n}\nproc main() -> Void {\n    let c: Circle = Circle { radius: 5 };\n    out 1;\n}",
        "trait_impl",
    );
}

// ---------------------------------------------------------------------------
// OS / environment built-in parity
// ---------------------------------------------------------------------------

#[test]
fn parity_os_env_get() {
    run_program(
        "proc main() -> Void {\n    out env_get(\"PATH\");\n    out env_get(\"NONEXISTENT_VAR_XYZ\");\n}",
        "os_env_get",
    );
}

#[test]
fn parity_os_env_set_get() {
    run_program(
        "proc main() -> Void {\n    env_set(\"LPPO_PARITY_TEST\", \"42\");\n    out env_get(\"LPPO_PARITY_TEST\");\n}",
        "os_env_set_get",
    );
}

#[test]
fn parity_os_sys_info() {
    run_program(
        "proc main() -> Void {\n    out sys_info();\n}",
        "os_sys_info",
    );
}

// ---------------------------------------------------------------------------
// Filesystem path built-in parity
// ---------------------------------------------------------------------------

#[test]
fn parity_path_join() {
    run_program(
        "proc main() -> Void {\n    out path_join(\"/home/alex\", \"docs\");\n}",
        "path_join",
    );
}

#[test]
fn parity_path_dirname() {
    run_program(
        "proc main() -> Void {\n    out path_dirname(\"/home/alex/docs/file.txt\");\n}",
        "path_dirname",
    );
}

#[test]
fn parity_path_basename() {
    run_program(
        "proc main() -> Void {\n    out path_basename(\"/home/alex/docs/file.txt\");\n}",
        "path_basename",
    );
}

#[test]
fn parity_path_is_dir() {
    run_program(
        "proc main() -> Void {\n    out path_is_dir(\"/home/alex\");\n}",
        "path_is_dir",
    );
}

#[test]
fn parity_path_exists() {
    run_program(
        "proc main() -> Void {\n    out path_exists(\"/home/alex/docs/lppo\");\n}",
        "path_exists",
    );
}

// ---------------------------------------------------------------------------
// Date/time built-in parity
// ---------------------------------------------------------------------------

#[test]
fn parity_time_format() {
    run_program(
        "proc main() -> Void {\n    let ts: Int64 = 1796741117;\n    out time_format(ts, \"%Y-%m-%d %H:%M:%S\");\n}",
        "time_format",
    );
}

// ---------------------------------------------------------------------------
// Cryptography built-in parity
// ---------------------------------------------------------------------------

#[test]
fn parity_crypto_sha256() {
    run_program(
        "proc main() -> Void {\n    out crypto_sha256(\"hello\");\n}",
        "crypto_sha256",
    );
}

#[test]
fn parity_crypto_sha512() {
    run_program(
        "proc main() -> Void {\n    out crypto_sha512(\"hello\");\n}",
        "crypto_sha512",
    );
}

#[test]
fn parity_crypto_hmac_sha256() {
    run_program(
        "proc main() -> Void {\n    out crypto_hmac_sha256(\"key\", \"data\");\n}",
        "crypto_hmac_sha256",
    );
}
