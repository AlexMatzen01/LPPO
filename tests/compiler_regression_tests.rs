//! Regression tests for the LPPO compiler.
//!
//! Covers: global/local variable & constant resolution, numeric type inference,
//! Int<->F64 conversion, mixed-type arithmetic, unary operators, const handling,
//! built-in function type checking, struct/field resolution, numeric operator
//! consistency, and end-to-end program execution.
//!
//! Type-checking is validated in-process via [`lppo::build_executor`]. End-to-end
//! execution is validated by spawning the built `lppo` binary and capturing stdout.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use lppo::{build_executor, LppoError};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn lppo_bin() -> PathBuf {
    let exe = env::current_exe().expect("current exe");
    // <target>/debug/deps/<test>  ->  <target>/debug/lppo
    let target_dir = exe.parent().expect("exe parent").parent().expect("target dir");
    target_dir.join("lppo")
}

fn typecheck_ok(source: &str) {
    build_executor(source).unwrap_or_else(|e| {
        panic!("expected type-check to succeed, got error:\n{}", e);
    });
}

/// Expect a type-check error and return it.
fn expect_err(source: &str) -> LppoError {
    match build_executor(source) {
        Err(e) => e,
        Ok(_) => panic!("expected a type-check error"),
    }
}

fn typecheck_err(source: &str, contains: &str) {
    let err = expect_err(source);
    let msg = err.to_string();
    assert!(
        msg.contains(contains),
        "expected error to contain '{contains}', got:\n{msg}"
    );
}

/// Write `source` to a uniquely-named temp .lppo file and run it, returning stdout.
fn run_lppo(source: &str) -> String {
    let dir = env::temp_dir().join("lppo_regression");
    fs::create_dir_all(&dir).unwrap();
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let file = dir.join(format!("regr_{id}_{}.lppo", std::process::id()));
    fs::write(&file, source).unwrap();
    let output = Command::new(&lppo_bin())
        .arg("run")
        .arg(&file)
        .output()
        .unwrap_or_else(|e| panic!("failed to run lppo binary: {e}"));
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("program failed to run:\n{stderr}");
    }
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// Compile `source` to a native executable with `lppo build`, run it, and
/// return stdout. Panics if compilation or execution fails.
fn run_lppo_native(source: &str) -> String {
    let dir = env::temp_dir().join("lppo_regression_native");
    fs::create_dir_all(&dir).unwrap();
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = dir.join(format!("regr_native_{id}_{}", std::process::id()));
    let file = base.with_extension("lppo");
    let exe = base.with_extension("");
    fs::write(&file, source).unwrap();
    let build = Command::new(&lppo_bin())
        .arg("build")
        .arg("-o")
        .arg(&exe)
        .arg(&file)
        .output()
        .unwrap_or_else(|e| panic!("failed to build lppo native: {e}"));
    if !build.status.success() {
        let stderr = String::from_utf8_lossy(&build.stderr);
        panic!("native build failed:\n{stderr}");
    }
    let output = Command::new(&exe).output().unwrap_or_else(|e| panic!("failed to run native: {e}"));
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("native program failed to run:\n{stderr}");
    }
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// Run `source` under both the interpreter and the native backend and assert
/// the outputs are identical. This guards against interpreter/native
/// divergence for float arguments, struct returns, and mixed arithmetic.
fn assert_native_matches_interpreter(source: &str) {
    let interpreted = run_lppo(source);
    let native = run_lppo_native(source);
    assert_eq!(
        interpreted, native,
        "interpreter and native output diverge:\ninterpreter: {interpreted:?}\nnative:    {native:?}"
    );
}

// ---------------------------------------------------------------------------
// P1: Global Variable / Constant Resolution
// ---------------------------------------------------------------------------

#[test]
fn global_constant_accessible_inside_procedure() {
    typecheck_ok(
        "const PI: Float64 = 3.14159;\nproc area(r: Float64) -> Float64 { return PI * r * r; }\n",
    );
    let out = run_lppo(
        "const PI: Float64 = 3.14159;\nproc area(r: Float64) -> Float64 { return PI * r * r; }\nproc main() -> Void { out area(2.0); }\n",
    );
    assert!(out.contains("12.56636"), "unexpected output: {out}");
}

#[test]
fn global_constant_used_in_expression_typechecks() {
    typecheck_ok("const LIMIT: Int64 = 100;\nproc is_below(v: Int64) -> Bool { return v < LIMIT; }\n");
}

// ---------------------------------------------------------------------------
// P2: Variable Scope Management
// ---------------------------------------------------------------------------

#[test]
fn local_variable_visible_in_if_and_loop_blocks() {
    typecheck_ok(
        "proc main() -> Void {\n\
         let x: Int64 = 1;\n\
         if x == 1 { let y: Int64 = 2; out y; }\n\
         let z: Int64 = 3;\n\
         while z > 0 { let w: Int64 = z; z = z - 1; }\n\
         }\n",
    );
}

#[test]
fn local_variable_not_visible_outside_block() {
    typecheck_err(
        "proc main() -> Void {\n\
         if true { let inner: Int64 = 5; }\n\
         out inner;\n\
         }\n",
        "unknown variable",
    );
}

#[test]
fn loop_variable_shadows_outer() {
    typecheck_ok(
        "proc main() -> Void {\n\
         let i: Int64 = 0;\n\
         for item: Int64 in [1, 2, 3] { let i: Int64 = item; out i; }\n\
         }\n",
    );
}

// ---------------------------------------------------------------------------
// P3: Numeric Type Inference
// ---------------------------------------------------------------------------

#[test]
fn integer_literal_infers_int64() {
    typecheck_ok("proc main() -> Void { let x: Int64 = 42; }\n");
    // Int64 widens to Float64, so assigning an integer literal to Float64 is valid.
    typecheck_ok("proc main() -> Void { let x: Float64 = 42; }\n");
    // A float literal cannot narrow into Int64 without an explicit conversion.
    typecheck_err("proc main() -> Void { let x: Int64 = 3.5; }\n", "Int64");
}

#[test]
fn float_literal_infers_float64() {
    typecheck_ok("proc main() -> Void { let x: Float64 = 3.5; }\n");
    typecheck_err("proc main() -> Void { let x: Int64 = 3.5; }\n", "Int64");
}

// ---------------------------------------------------------------------------
// P4: Numeric Type Conversion
// ---------------------------------------------------------------------------

#[test]
fn int_to_f64_and_f64_to_int_typecheck_and_run() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out int_to_f64(7);\n\
         out f64_to_int(3.9);\n\
         }\n",
    );
    let out = run_lppo(
        "proc main() -> Void {\n\
         out int_to_f64(7);\n\
         out f64_to_int(3.9);\n\
         }\n",
    );
    assert!(out.contains("7"), "unexpected output: {out}");
    assert!(out.contains("3"), "unexpected output: {out}");
}

#[test]
fn cast_between_int_and_float() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out cast<Float64>(42);\n\
         out cast<Int64>(3.9);\n\
         }\n",
    );
}

// ---------------------------------------------------------------------------
// P5: Mixed-Type Arithmetic
// ---------------------------------------------------------------------------

#[test]
fn mixed_int_float_arithmetic() {
    typecheck_ok("proc main() -> Void { out 1 + 2.5; }\n");
    let out = run_lppo("proc main() -> Void { out 1 + 2.5; }\n");
    assert!(out.contains("3.5"), "unexpected output: {out}");
}

#[test]
fn mixed_type_comparison() {
    typecheck_ok("proc main() -> Void { out 5 > 3.2; }\n");
    let out = run_lppo("proc main() -> Void { out 5 > 3.2; }\n");
    assert!(out.contains("true"), "unexpected output: {out}");
}

#[test]
fn int_plus_float_returns_float() {
    typecheck_ok(
        "proc main() -> Void {\n\
         let r: Float64 = 1 + 2.5;\n\
         out r;\n\
         }\n",
    );
}

// ---------------------------------------------------------------------------
// P6: Unary Operator Support
// ---------------------------------------------------------------------------

#[test]
fn negation_works_on_int_and_float() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out -5;\n\
         out -2.5;\n\
         }\n",
    );
    let out = run_lppo("proc main() -> Void { out -5; out -2.5; }\n");
    assert!(out.contains("-5"), "unexpected output: {out}");
    assert!(out.contains("-2.5"), "unexpected output: {out}");
}

#[test]
fn negation_of_bool_rejected() {
    typecheck_err("proc main() -> Void { out -true; }\n", "negation requires");
}

// ---------------------------------------------------------------------------
// P7: Constant Handling
// ---------------------------------------------------------------------------

#[test]
fn const_declaration_global_and_local() {
    typecheck_ok(
        "const MAX: Int64 = 100;\n\
         proc main() -> Void {\n\
         const LOCAL: Int64 = 7;\n\
         out MAX;\n\
         out LOCAL;\n\
         }\n",
    );
}

#[test]
fn const_type_mismatch_rejected() {
    typecheck_err(
        "const BAD: Int64 = 3.5;\n",
        "constant 'BAD' declared as Int64 but assigned Float64",
    );
}

// ---------------------------------------------------------------------------
// P8: Built-in Function Type Checking
// ---------------------------------------------------------------------------

#[test]
fn sqrt_f64_and_random_have_documented_types() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out sqrt_f64(4.0);\n\
         out sqrt_f64(4);\n\
         out random(1, 10);\n\
         }\n",
    );
    // sqrt_f64 requires a float argument: a bool is not numeric.
    typecheck_err("proc main() -> Void { out sqrt_f64(true); }\n", "sqrt_f64");
    // random requires integer bounds.
    typecheck_err("proc main() -> Void { out random(1.5, 2); }\n", "random");
}

#[test]
fn f64_math_builtins_typecheck_and_run() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out abs_f64(-4.5);\n\
         out min_f64(3.0, 7.0);\n\
         out max_f64(3.0, 7.0);\n\
         out pow_f64(2.0, 3.0);\n\
         }\n",
    );
    let out = run_lppo(
        "proc main() -> Void {\n\
         out abs_f64(-4.5);\n\
         out min_f64(3.0, 7.0);\n\
         out max_f64(3.0, 7.0);\n\
         out pow_f64(2.0, 3.0);\n\
         }\n",
    );
    assert!(out.contains("4.5"), "unexpected output: {out}");
    assert!(out.contains("3"), "unexpected output: {out}");
    assert!(out.contains("7"), "unexpected output: {out}");
    assert!(out.contains("8"), "unexpected output: {out}");
}

// ---------------------------------------------------------------------------
// P9: Compiler Error Diagnostics
// ---------------------------------------------------------------------------

#[test]
fn type_error_reports_expected_and_actual_types() {
    let err = expect_err("proc main() -> Void { let x: Int64 = 3.5; }\n");
    let msg = err.to_string();
    assert!(msg.contains("Int64"), "missing expected type in: {msg}");
    assert!(msg.contains("Float64"), "missing actual type in: {msg}");
}

#[test]
fn unknown_variable_reports_name() {
    let err = expect_err("proc main() -> Void { out missing_var; }\n");
    assert!(err.to_string().contains("missing_var"));
}

// ---------------------------------------------------------------------------
// P10: Struct and Field Resolution
// ---------------------------------------------------------------------------

#[test]
fn struct_declaration_constructor_field_access_and_return() {
    typecheck_ok(
        "struct Point { x: Float64, y: Float64 }\n\
         proc make(x: Float64, y: Float64) -> Point {\n\
         return Point { x: x, y: y };\n\
         }\n\
         proc main() -> Void {\n\
         let p: Point = make(1.0, 2.0);\n\
         out p.x;\n\
         out p.y;\n\
         }\n",
    );
    let out = run_lppo(
        "struct Point { x: Float64, y: Float64 }\n\
         proc make(x: Float64, y: Float64) -> Point { return Point { x: x, y: y }; }\n\
         proc main() -> Void {\n\
         let p: Point = make(1.0, 2.0);\n\
         out p.x;\n\
         out p.y;\n\
         }\n",
    );
    assert!(out.contains("1"), "unexpected output: {out}");
    assert!(out.contains("2"), "unexpected output: {out}");
}

#[test]
fn unknown_struct_field_rejected() {
    typecheck_err(
        "struct Point { x: Int64 }\nproc main() -> Void { let p: Point = Point { x: 1 }; out p.z; }\n",
        "has no field 'z'",
    );
}

#[test]
fn struct_init_field_type_mismatch_rejected() {
    typecheck_err(
        "struct Point { x: Int64 }\nproc main() -> Void { let p: Point = Point { x: 1.5 }; }\n",
        "expects Int64 but got Float64",
    );
}

// ---------------------------------------------------------------------------
// P11: Numeric Operator Consistency
// ---------------------------------------------------------------------------

#[test]
fn arithmetic_operators_typecheck() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out 10 + 5;\n\
         out 10 - 5;\n\
         out 10 * 5;\n\
         out 10 / 5;\n\
         out 10 % 3;\n\
         out 2 ^ 10;\n\
         out 2 ** 10;\n\
         }\n",
    );
    let out = run_lppo(
        "proc main() -> Void {\n\
         out 10 + 5;\n\
         out 10 - 5;\n\
         out 10 * 5;\n\
         out 10 / 5;\n\
         out 10 % 3;\n\
         out 2 ^ 10;\n\
         out 2 ** 10;\n\
         }\n",
    );
    assert!(out.contains("15"), "unexpected output: {out}");
    assert!(out.contains("5"), "unexpected output: {out}");
    assert!(out.contains("50"), "unexpected output: {out}");
    assert!(out.contains("2"), "unexpected output: {out}");
    assert!(out.contains("1"), "unexpected output: {out}");
    assert!(out.contains("8"), "unexpected output: {out}");
    assert!(out.contains("1024"), "unexpected output: {out}");
}

#[test]
fn comparison_operators_return_bool() {
    typecheck_ok(
        "proc main() -> Void {\n\
         out 1 == 1;\n\
         out 1 != 2;\n\
         out 1 < 2;\n\
         out 1 <= 2;\n\
         out 2 > 1;\n\
         out 2 >= 1;\n\
         }\n",
    );
}

#[test]
fn assignment_type_mismatch_rejected() {
    typecheck_err(
        "proc main() -> Void { let x: Int64 = 1; x = 2.5; }\n",
        "cannot assign",
    );
}

// ---------------------------------------------------------------------------
// P15: End-to-End Program (structs, procedures, floats, loops, multiple functions)
// ---------------------------------------------------------------------------

#[test]
fn end_to_end_program() {
    let out = run_lppo(
        "struct Rect { w: Float64, h: Float64 }\n\
         const PI: Float64 = 3.14159;\n\
         proc area(r: Rect) -> Float64 { return r.w * r.h; }\n\
         proc circle_area(r: Float64) -> Float64 { return PI * r * r; }\n\
         proc main() -> Void {\n\
         let r: Rect = Rect { w: 4.0, h: 5.0 };\n\
         out area(r);\n\
         out circle_area(3.0);\n\
         let total: Int64 = 0;\n\
         for i: Int64 in [1, 2, 3, 4, 5] { total = total + i; }\n\
         out total;\n\
         }\n",
    );
    assert!(out.contains("20"), "unexpected output: {out}");
    assert!(out.contains("28.2743"), "unexpected output: {out}");
    assert!(out.contains("15"), "unexpected output: {out}");
}

// ---------------------------------------------------------------------------
// Compound Assignment Operators
// ---------------------------------------------------------------------------

#[test]
fn compound_add_assign() {
    typecheck_ok("proc main() -> Void { let x: Int64 = 5; x += 3; out x; }\n");
    let out = run_lppo("proc main() -> Void { let x: Int64 = 5; x += 3; out x; }\n");
    assert!(out.contains("8"), "unexpected output: {out}");
}

#[test]
fn compound_sub_mul_div_mod_assign() {
    typecheck_ok(
        "proc main() -> Void {\n\
         let x: Int64 = 10;\n\
         x -= 4;\n\
         x *= 3;\n\
         x /= 2;\n\
         x %= 4;\n\
         out x;\n\
         }\n",
    );
    let out = run_lppo(
        "proc main() -> Void {\n\
         let x: Int64 = 10;\n\
         x -= 4;\n\
         x *= 3;\n\
         x /= 2;\n\
         x %= 4;\n\
         out x;\n\
         }\n",
    );
    // 10-4=6, 6*3=18, 18/2=9, 9%4=1
    assert!(out.contains("1"), "unexpected output: {out}");
}

#[test]
fn compound_pow_assign() {
    typecheck_ok("proc main() -> Void { let x: Int64 = 2; x **= 10; out x; }\n");
    let out = run_lppo("proc main() -> Void { let x: Int64 = 2; x **= 10; out x; }\n");
    assert!(out.contains("1024"), "unexpected output: {out}");
}

#[test]
fn compound_bitwise_assign() {
    typecheck_ok(
        "proc main() -> Void {\n\
         let x: Int64 = 12;\n\
         x &= 5;\n\
         x |= 2;\n\
         x ^= 7;\n\
         out x;\n\
         }\n",
    );
    let out = run_lppo(
        "proc main() -> Void {\n\
         let x: Int64 = 12;\n\
         x &= 5;\n\
         x |= 2;\n\
         x ^= 7;\n\
         out x;\n\
         }\n",
    );
    // 12 & 5 = 4, 4 | 2 = 6, 6 ^ 7 = 1
    assert!(out.contains("1"), "unexpected output: {out}");
}

#[test]
fn compound_shift_assign() {
    typecheck_ok("proc main() -> Void { let x: Int64 = 1; x <<= 3; out x; }\n");
    let out = run_lppo("proc main() -> Void { let x: Int64 = 1; x <<= 3; out x; }\n");
    assert!(out.contains("8"), "unexpected output: {out}");
}

#[test]
fn compound_assign_float_promotion() {
    typecheck_ok("proc main() -> Void { let x: Float64 = 2.0; x += 3.5; out x; }\n");
    let out = run_lppo("proc main() -> Void { let x: Float64 = 2.0; x += 3.5; out x; }\n");
    assert!(out.contains("5.5"), "unexpected output: {out}");
}

#[test]
fn compound_assign_to_undeclared_rejected() {
    typecheck_err("proc main() -> Void { of_scope += 1; }\n", "unknown variable");
}

#[test]
fn compound_assign_type_mismatch_rejected() {
    // Int variable += float is allowed (widening result Float64 assigned back to Int -> mismatch)
    typecheck_err(
        "proc main() -> Void { let x: Int64 = 5; x += 3.5; }\n",
        "cannot assign",
    );
}

#[test]
fn compound_assign_bool_arithmetic_rejected() {
    typecheck_err(
        "proc main() -> Void { let x: Bool = true; x += 1; }\n",
        "compound assignment",
    );
}

// ---------------------------------------------------------------------------
// Native backend: float arguments, returns, struct fields, mixed arithmetic
// ---------------------------------------------------------------------------

#[test]
fn float64_user_proc_argument_and_return_match_native() {
    let source =
        "proc echo(d: Float64) -> Float64 { return d; }\nproc main() -> Void {\n\
         out echo(200.0);\n\
         out echo(0.0);\n\
         out echo(1000.0);\n\
         }\n";
    assert_native_matches_interpreter(source);
    let out = run_lppo(source);
    assert!(out.contains("200"), "unexpected output: {out}");
    assert!(out.contains("1000"), "unexpected output: {out}");
}

#[test]
fn float64_output_formatting_matches_native() {
    let source =
        "proc main() -> Void {\n\
         out 100.0;\n\
         out 3.5;\n\
         out -2.5;\n\
         }\n";
    assert_native_matches_interpreter(source);
}

#[test]
fn mixed_int_float_arithmetic_matches_native() {
    let source =
        "proc main() -> Void {\n\
         out 1 + 2.5;\n\
         let hits: Int64 = 9;\n\
         let ray_count: Int64 = 10;\n\
         out (hits * 100.0) / (ray_count * 1.0);\n\
         }\n";
    assert_native_matches_interpreter(source);
    let out = run_lppo(source);
    assert!(out.contains("3.5"), "unexpected output: {out}");
    assert!(out.contains("90"), "unexpected output: {out}");
}

#[test]
fn struct_with_bool_and_float_fields_matches_native() {
    let source =
        "struct RayResult { hit: Bool, distance: Float64 }\n\
         proc make(h: Bool, d: Float64) -> RayResult {\n\
         return RayResult { hit: h, distance: d };\n\
         }\n\
         proc main() -> Void {\n\
         let r: RayResult = make(true, 12.5);\n\
         out r.hit;\n\
         out r.distance;\n\
         let r2: RayResult = make(false, 0.0);\n\
         out r2.hit;\n\
         out r2.distance;\n\
         }\n";
    assert_native_matches_interpreter(source);
}

#[test]
fn float64_division_matches_native() {
    // hits * 100.0 / (ray_count * 1.0) must use floating-point division.
    let source =
        "proc main() -> Void {\n\
         let hits: Int64 = 9;\n\
         let ray_count: Int64 = 10;\n\
         let hit_rate: Float64 = (hits * 100.0) / (ray_count * 1.0);\n\
         out hit_rate;\n\
         }\n";
    assert_native_matches_interpreter(source);
    let out = run_lppo(source);
    assert!(out.contains("90"), "unexpected output: {out}");
}


