//! LPPO C codegen backend module entry point.
//!
//! Translates compiled LPPO bytecode (`ProcedureBody`) into C source code,
//! which is then compiled by the system C compiler (`cc`) into a native
//! executable.
//!
//! Pipeline:
//!   ProcedureBody (bytecode)  -->  C source (.c)  -->  .o object  -->  linked executable
//!
//! All values are represented as `int64_t` in C:
//!   - Int64   -> i64
//!   - Bool    -> i64 (0 or 1)
//!   - Float   -> i64 (bitcast)
//!   - Str     -> i64 (ptrtoint of char* global)
//!   - Arr<T>  -> i64 (ptrtoint of heap array struct)
//!   - Void    -> ()

mod expr;
mod proc;
mod stmt;
mod target;

pub use expr::*;
pub use proc::*;
pub use stmt::*;
pub use target::*;

use crate::ast::TypeAnnotation;
use crate::runtime::{ProcedureBody};
use std::collections::HashMap;

/// A lambda lifted to a standalone static C function during closure conversion.
///
/// `index` is its unique id (emitted as `lppo_closure_<index>`), `params` are
/// the closure's parameter names, `body` is the closure body expression, and
/// `captures` are the free variables (in order) taken from the enclosing scope
/// and passed as leading `int64_t` arguments.
#[derive(Clone)]
pub struct ClosureInfo {
    pub index: i64,
    pub params: Vec<String>,
    pub captures: Vec<String>,
    pub body: crate::ast::Expr,
}

/// Top-level entry: compile all procedures into C source code string.
pub fn compile_program_to_c(
    procedures: &HashMap<String, ProcedureBody>,
    native_decls: &[String],
) -> Result<String, String> {
    generate_ir_text(procedures, native_decls)
}

/// Generate complete C source code text from all procedures.
fn generate_ir_text(
    procedures: &HashMap<String, ProcedureBody>,
    native_decls: &[String],
) -> Result<String, String> {
    let mut out = String::new();

    // C headers and runtime declarations
    out.push_str("#include <stdio.h>\n");
    out.push_str("#include <stdlib.h>\n");
    out.push_str("#include <string.h>\n");
    out.push_str("#include <stdint.h>\n");
    out.push_str("#include <stdarg.h>\n");
    out.push_str("#include <setjmp.h>\n");
    out.push_str("#include <pthread.h>\n");
    out.push_str("#include <math.h>\n\n");

    // External declarations for native package functions (e.g. from `use LPPNet;`).
    if !native_decls.is_empty() {
        out.push_str("/* Native package functions */\n");
        for decl in native_decls {
            out.push_str(decl);
            out.push_str("\n");
        }
        out.push_str("\n");
    }

    // Exception-handling machinery for try/catch/finally in compiled code.
    out.push_str("/* Exception handling state */\n");
    out.push_str("static jmp_buf lppo_exc_stack[64];\n");
    out.push_str("static int lppo_exc_sp = 0;\n");
    out.push_str("static char* lppo_exc_msg = NULL;\n");
    out.push_str("\n");
    out.push_str("static void lppo_rt_throw_impl(const char* msg) {\n");
    out.push_str("    lppo_exc_msg = (char*)msg;\n");
    out.push_str("    if (lppo_exc_sp > 0) {\n");
    out.push_str("        longjmp(lppo_exc_stack[lppo_exc_sp - 1], 1);\n");
    out.push_str("    } else {\n");
    out.push_str("        fprintf(stderr, \"error: %s\\n\", msg ? msg : \"unknown error\");\n");
    out.push_str("        exit(1);\n");
    out.push_str("    }\n");
    out.push_str("}\n");
    out.push_str("static const char* lppo_rt_exc_msg(void) { return lppo_exc_msg; }\n");
    out.push_str("static void lppo_rt_exc_clear(void) { lppo_exc_msg = NULL; }\n");
    out.push_str("static int64_t lppo_rt_div(int64_t a, int64_t b) {\n");
    out.push_str("    if (b == 0) { lppo_rt_throw_impl(\"type error: division by zero\"); }\n");
    out.push_str("    return a / b;\n");
    out.push_str("}\n");
    out.push_str("static int64_t lppo_rt_mod(int64_t a, int64_t b) {\n");
    out.push_str("    if (b == 0) { lppo_rt_throw_impl(\"division by zero\"); }\n");
    out.push_str("    return a % b;\n");
    out.push_str("}\n");
    out.push_str("\n");

    // Declare all runtime built-in functions.
    declare_builtins_c(&mut out);
    emit_c_helpers(&mut out);

    // Build string pool and index map.
    let mut string_pool: Vec<String> = Vec::new();
    collect_strings(procedures, &mut string_pool);
    let string_indices: std::collections::HashMap<String, usize> = string_pool
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), i))
        .collect();

    // Emit string globals.
    for (idx, s) in string_pool.iter().enumerate() {
        let bytes = s.as_bytes();
        let mut escaped = String::with_capacity(bytes.len() + 2);
        for b in bytes {
            match b {
                b'\\' => escaped.push_str("\\\\"),
                b'"' => escaped.push_str("\\\""),
                b'\n' => escaped.push_str("\\n"),
                b'\r' => escaped.push_str("\\r"),
                b'\t' => escaped.push_str("\\t"),
                b if *b >= 0x20 && *b < 0x7f => escaped.push(*b as char),
                _ => escaped.push_str(&format!("\\{:02X}", b)),
            }
        }
        out.push_str(&format!(
            "static const char* str_{} = \"{}\";\n",
            idx, escaped
        ));
    }
    out.push_str("\n");

    // Build procedure return types map.
    let proc_return_types: HashMap<String, TypeAnnotation> = procedures
        .iter()
        .map(|(name, body)| (name.clone(), body.return_type.clone().unwrap_or(TypeAnnotation::Void)))
        .collect();

    // ------------------------------------------------------------------
    // Closure conversion: collect every `Expr::Closure` across the whole
    // program, assign each a stable index, codegen each procedure body
    // (recording closures as they are discovered), then emit lifted closure
    // functions *before* the procedures that call them.
    // ------------------------------------------------------------------
    let mut closures: Vec<ClosureInfo> = Vec::new();
    let mut closure_counter: i64 = 0;
    let mut parfor_helpers: Vec<String> = Vec::new();
    let mut spawn_helpers: Vec<String> = Vec::new();
    let mut proc_codes: Vec<(String, String)> = Vec::new();

    // Whole-program closure pre-collection: assign every closure that appears
    // directly in a procedure body a stable index and pre-compute its captures.
    // This guarantees that indirect closure calls (e.g. higher-order parameters)
    // can dispatch to any closure regardless of the order procedures are codegen'd.
    collect_all_closures(procedures, &mut closures, &mut closure_counter);

    // Reset the counter so per-procedure codegen walks closures 0..N-1 as a
    // sequence (lookup mode); closure-body emit then resumes appending from N.
    closure_counter = 0;

    for (name, body) in procedures {
        let c_name = c_fn_name(name);
        let code = compile_procedure_ir(
            &c_name,
            body,
            &string_indices,
            &proc_return_types,
            procedures,
            &mut closures,
            &mut closure_counter,
            &mut parfor_helpers,
            &mut spawn_helpers,
        )?;
        proc_codes.push((c_name, code));
    }

    // Forward declarations for spawned-task helpers. They are defined after the
    // procedure bodies (they may call user procedures), but procedure bodies
    // reference them via pthread_create, so declare them up front.
    for i in 0..spawn_helpers.len() {
        out.push_str(&format!("static void* lppo_spawn_{}(void*);\n", i));
    }

    // Emit lifted closure functions (file scope, before procedures that call them).
    // Use a while loop because emitting a closure body can discover nested
    // closures that are appended to `closures` and must also be emitted.
    // Forward declarations for lifted closures (they may reference each other),
    // then their definitions.
    for cl in &closures {
        out.push_str(&format!(
            "static int64_t lppo_closure_{}({});\n",
            cl.index,
            closure_param_decls(cl)
        ));
    }
    let mut i = 0;
    while i < closures.len() {
        let cl = closures[i].clone();
        out.push_str(&emit_closure_function(
            &cl,
            &string_indices,
            &proc_return_types,
            procedures,
            &mut closures,
            &mut closure_counter,
            &mut spawn_helpers,
        )?);
        i += 1;
    }

    // Emit parallel_for helper functions (file scope).
    for helper in &parfor_helpers {
        out.push_str(helper);
        out.push_str("\n");
    }
    out.push_str("\n");

    // Forward declarations so procedures can be called in any order.
    for (name, body) in procedures {
        let c_name = c_fn_name(name);
        let ret = match body.return_type {
            Some(TypeAnnotation::Void) | None => "void",
            _ => "int64_t",
        };
        let params = if body.params.is_empty() {
            "void".to_string()
        } else {
            body.params
                .iter()
                .map(|(p, _, _)| format!("int64_t {}", crate::codegen_c::stmt::c_ident(p)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!("static {} {}({});\n", ret, c_name, params));
    }
    out.push_str("\n");

    // Emit each procedure body as a C function.
    for (c_name, code) in proc_codes {
        out.push_str(&code);
        out.push_str("\n");
    }

    // Emit spawned-task helper definitions (after procedure bodies so they can
    // call user procedures).
    for helper in &spawn_helpers {
        out.push_str(helper);
        out.push_str("\n");
    }
    out.push_str("\n");

    // Emit synthetic `main` wrapper. It forwards command-line arguments to the
    // LPPO `main` procedure's parameters, converting each string to the
    // declared parameter type.
    if let Some(main_body) = procedures.get("main") {
        let main_cname = c_fn_name("main");
        let nparams = main_body.params.len();
        out.push_str("int main(int argc, char** argv) {\n");
        out.push_str(&format!(
            "    if (argc - 1 != {}) {{\n",
            nparams
        ));
        out.push_str(&format!(
            "        fprintf(stderr, \"error: 'main' expects {} program argument(s), got %d\\n\", argc - 1);\n",
            nparams
        ));
        out.push_str("        return 1;\n    }\n");
        let mut conv_args: Vec<String> = Vec::new();
        for (i, (name, typ, _)) in main_body.params.iter().enumerate() {
            let cname = crate::codegen_c::stmt::c_ident(name);
            let conv = arg_conversion_expr(typ, i, name);
            out.push_str(&format!("    int64_t {} = {};\n", cname, conv));
            conv_args.push(cname);
        }
        match main_body.return_type {
            Some(crate::ast::TypeAnnotation::Void) | None => {
                if conv_args.is_empty() {
                    out.push_str(&format!("    {}();\n", main_cname));
                } else {
                    out.push_str(&format!("    {}({});\n", main_cname, conv_args.join(", ")));
                }
                out.push_str("    return 0;\n");
            }
            _ => {
                if conv_args.is_empty() {
                    out.push_str(&format!("    int64_t r = {}();\n", main_cname));
                } else {
                    out.push_str(&format!(
                        "    int64_t r = {}({});\n",
                        main_cname,
                        conv_args.join(", ")
                    ));
                }
                out.push_str("    return (int)r;\n");
            }
        }
        out.push_str("}\n");
    } else {
        out.push_str("int main(int argc, char** argv) {\n");
        out.push_str("    (void)argc; (void)argv;\n");
        out.push_str("    return 0;\n");
    }

    Ok(out)
}

/// Collect all string literals from procedures into the string pool.
fn collect_strings(
    procedures: &HashMap<String, ProcedureBody>,
    pool: &mut Vec<String>,
) {
    for body in procedures.values() {
        collect_strings_in_ops(&body.operations, pool);
        // Also collect strings from parameter default values, which are
        // emitted at call sites and must be in the string pool.
        for (_, _, default) in &body.params {
            if let Some(default) = default {
                collect_strings_in_expr(default, pool);
            }
        }
    }
}

fn collect_strings_in_ops(ops: &[crate::runtime::Operation], pool: &mut Vec<String>) {
    use crate::runtime::Operation;
    for op in ops {
        match op {
            Operation::Emit(exprs) | Operation::Parallel(exprs) => {
                for e in exprs {
                    collect_strings_in_expr(e, pool);
                }
            }
            Operation::Let(_, e) => collect_strings_in_expr(e, pool),
            Operation::Return(Some(e)) => collect_strings_in_expr(e, pool),
            Operation::ExprStatement(e) => collect_strings_in_expr(e, pool),
            Operation::Call(_, args) => {
                for a in args {
                    collect_strings_in_expr(a, pool);
                }
            }
            Operation::Input { prompt, .. } => {
                if let Some(p) = prompt {
                    collect_strings_in_expr(p, pool);
                }
            }
            Operation::Alloc { size, .. } => collect_strings_in_expr(size, pool),
            Operation::If { cond, then_ops, elifs, else_ops } => {
                collect_strings_in_expr(cond, pool);
                collect_strings_in_ops(then_ops, pool);
                for (ec, eops) in elifs {
                    collect_strings_in_expr(ec, pool);
                    collect_strings_in_ops(eops, pool);
                }
                if let Some(eops) = else_ops {
                    collect_strings_in_ops(eops, pool);
                }
            }
            Operation::While { cond, ops, .. } => {
                collect_strings_in_expr(cond, pool);
                collect_strings_in_ops(ops, pool);
            }
            Operation::For { iterable, ops, .. } => {
                collect_strings_in_expr(iterable, pool);
                collect_strings_in_ops(ops, pool);
            }
            Operation::Loop { ops, .. }
            | Operation::Scope { ops }
            | Operation::Unsafe { ops }
            | Operation::MemBlock { ops }
            | Operation::Spawn { ops }
            | Operation::ParallelFor { ops, .. } => collect_strings_in_ops(ops, pool),
            Operation::Pause { prompt, timeout_ms, until, on_mismatch, on_timeout, .. } => {
                for e in [prompt, timeout_ms, until, on_mismatch, on_timeout].into_iter().flatten() {
                    collect_strings_in_expr(e, pool);
                }
            }
            Operation::Throw { message } => collect_strings_in_expr(message, pool),
            Operation::Try {
                try_ops,
                catch_ops,
                finally_ops,
                ..
            } => {
                collect_strings_in_ops(try_ops, pool);
                collect_strings_in_ops(catch_ops, pool);
                collect_strings_in_ops(finally_ops, pool);
            }
            _ => {}
        }
    }
}

fn collect_strings_in_expr(expr: &crate::ast::Expr, pool: &mut Vec<String>) {
    use crate::ast::Expr;
    match expr {
        Expr::Str(s) => {
            if !pool.iter().any(|p| p == s) {
                pool.push(s.clone());
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_strings_in_expr(left, pool);
            collect_strings_in_expr(right, pool);
        }
        Expr::UnaryOp { operand, .. } => collect_strings_in_expr(operand, pool),
        Expr::Cast { expr, .. } => collect_strings_in_expr(expr, pool),
        Expr::Ref { target, .. } | Expr::Borrow { target, .. } => {
            collect_strings_in_expr(target, pool)
        }
        Expr::Deref(inner) => collect_strings_in_expr(inner, pool),
        Expr::Index { target, index } => {
            collect_strings_in_expr(target, pool);
            collect_strings_in_expr(index, pool);
        }
        Expr::MethodCall { target, args, .. } => {
            collect_strings_in_expr(target, pool);
            for a in args {
                collect_strings_in_expr(a, pool);
            }
        }
        Expr::Call { func, args } => {
            collect_strings_in_expr(func, pool);
            for a in args {
                collect_strings_in_expr(a, pool);
            }
        }
        Expr::Array(items) => {
            for a in items {
                collect_strings_in_expr(a, pool);
            }
        }
        Expr::Tuple(items) => {
            for a in items {
                collect_strings_in_expr(a, pool);
            }
        }
        Expr::EnumVariant { args, .. } => {
            for a in args {
                collect_strings_in_expr(a, pool);
            }
        }
        Expr::Range { start, end, .. } => {
            collect_strings_in_expr(start, pool);
            collect_strings_in_expr(end, pool);
        }
        Expr::Closure { body, .. } => collect_strings_in_expr(body, pool),
        Expr::FString { parts } => {
            for part in parts {
                if let crate::ast::FStringPart::Expr(e) = part {
                    collect_strings_in_expr(e, pool);
                }
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, e) in fields {
                collect_strings_in_expr(e, pool);
            }
        }
        _ => {}
    }
}

/// Collect every `Expr::Closure` that appears directly in procedure bodies
/// (recursing into control-flow sub-bodies, but NOT descending into closure
/// bodies themselves — those are discovered later during
/// `emit_closure_function`). Assigns each a stable index and pre-computes its
/// capture list so that indirect closure calls in any procedure can dispatch
/// to any closure regardless of codegen order.
fn collect_all_closures(
    procedures: &HashMap<String, ProcedureBody>,
    closures: &mut Vec<ClosureInfo>,
    closure_counter: &mut i64,
) {
    for (_name, body) in procedures {
        // Parameters are locals too: closures may capture them, so they must be
        // part of the enclosing scope's local names when computing captures.
        let mut local_names: Vec<String> =
            body.params.iter().map(|(n, _, _)| n.clone()).collect();
        collect_locals(&body.operations, &mut local_names);
        collect_closures_in_ops(&body.operations, closures, closure_counter, &local_names);
    }
}

/// Walk operation sub-bodies looking for closure literals.
fn collect_closures_in_ops(
    ops: &[crate::runtime::Operation],
    closures: &mut Vec<ClosureInfo>,
    closure_counter: &mut i64,
    local_names: &[String],
) {
    use crate::runtime::Operation;
    for op in ops {
        match op {
            Operation::Emit(exprs) | Operation::Parallel(exprs) => {
                for e in exprs {
                    collect_closures_in_expr(e, closures, closure_counter, local_names);
                }
            }
            Operation::Input { prompt, .. } => {
                if let Some(e) = prompt {
                    collect_closures_in_expr(e, closures, closure_counter, local_names);
                }
            }
            Operation::Alloc { size, .. } => {
                collect_closures_in_expr(size, closures, closure_counter, local_names);
            }
            Operation::IndexedAssignment { index, value, .. } => {
                collect_closures_in_expr(index, closures, closure_counter, local_names);
                collect_closures_in_expr(value, closures, closure_counter, local_names);
            }
            Operation::Call(_, args) => {
                for arg in args {
                    collect_closures_in_expr(arg, closures, closure_counter, local_names);
                }
            }
            Operation::CompoundAssignment { value, .. } => {
                collect_closures_in_expr(value, closures, closure_counter, local_names);
            }
            Operation::Let(_, e) => {
                collect_closures_in_expr(e, closures, closure_counter, local_names);
            }
            Operation::If {
                cond,
                then_ops,
                elifs,
                else_ops,
                ..
            } => {
                collect_closures_in_expr(cond, closures, closure_counter, local_names);
                collect_closures_in_ops(then_ops, closures, closure_counter, local_names);
                for (ec, eops) in elifs {
                    collect_closures_in_expr(ec, closures, closure_counter, local_names);
                    collect_closures_in_ops(eops, closures, closure_counter, local_names);
                }
                if let Some(eops) = else_ops {
                    collect_closures_in_ops(eops, closures, closure_counter, local_names);
                }
            }
            Operation::While { cond, ops, .. } => {
                collect_closures_in_expr(cond, closures, closure_counter, local_names);
                collect_closures_in_ops(ops, closures, closure_counter, local_names);
            }
            Operation::For { iterable, ops, .. } => {
                collect_closures_in_expr(iterable, closures, closure_counter, local_names);
                collect_closures_in_ops(ops, closures, closure_counter, local_names);
            }
            Operation::Loop { ops, .. }
            | Operation::Scope { ops }
            | Operation::Unsafe { ops }
            | Operation::MemBlock { ops }
            | Operation::Spawn { ops } => {
                collect_closures_in_ops(ops, closures, closure_counter, local_names);
            }
            Operation::ParallelFor { start, end, ops, .. } => {
                collect_closures_in_expr(start, closures, closure_counter, local_names);
                collect_closures_in_expr(end, closures, closure_counter, local_names);
                collect_closures_in_ops(ops, closures, closure_counter, local_names);
            }
            Operation::Return(Some(e)) => {
                collect_closures_in_expr(e, closures, closure_counter, local_names);
            }
            Operation::Throw { message: e } => {
                collect_closures_in_expr(e, closures, closure_counter, local_names);
            }
            Operation::Pause {
                prompt,
                timeout_ms,
                until,
                on_mismatch,
                on_timeout,
                ..
            } => {
                for e in prompt
                    .iter()
                    .chain(timeout_ms.iter())
                    .chain(until.iter())
                    .chain(on_mismatch.iter())
                    .chain(on_timeout.iter())
                {
                    collect_closures_in_expr(e, closures, closure_counter, local_names);
                }
            }
            Operation::ExprStatement(e) => {
                collect_closures_in_expr(e, closures, closure_counter, local_names);
            }
            Operation::Try {
                try_ops,
                catch_ops,
                finally_ops,
                ..
            } => {
                collect_closures_in_ops(try_ops, closures, closure_counter, local_names);
                collect_closures_in_ops(catch_ops, closures, closure_counter, local_names);
                collect_closures_in_ops(finally_ops, closures, closure_counter, local_names);
            }
            _ => {}
        }
    }
}

/// Walk an expression tree looking for closure literals. When an
/// `Expr::Closure` is found it is registered (with a stable index) and its body
/// is NOT descended into — nested closures inside closure bodies are discovered
/// later by `emit_closure_function`.
fn collect_closures_in_expr(
    expr: &crate::ast::Expr,
    closures: &mut Vec<ClosureInfo>,
    closure_counter: &mut i64,
    local_names: &[String],
) {
    use crate::ast::Expr;
    match expr {
        Expr::Closure { params, body, .. } => {
            let param_names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
            let captures = closure_captures(body, &param_names, local_names);
            closures.push(ClosureInfo {
                index: *closure_counter,
                params: param_names,
                captures,
                body: body.as_ref().clone(),
            });
            *closure_counter += 1;
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_closures_in_expr(left, closures, closure_counter, local_names);
            collect_closures_in_expr(right, closures, closure_counter, local_names);
        }
        Expr::UnaryOp { operand, .. } => {
            collect_closures_in_expr(operand, closures, closure_counter, local_names);
        }
        Expr::Array(items) => {
            for a in items {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        Expr::Index { target, index } => {
            collect_closures_in_expr(target, closures, closure_counter, local_names);
            collect_closures_in_expr(index, closures, closure_counter, local_names);
        }
        Expr::MethodCall { target, args, .. } => {
            collect_closures_in_expr(target, closures, closure_counter, local_names);
            for a in args {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        Expr::Call { func, args } => {
            collect_closures_in_expr(func, closures, closure_counter, local_names);
            for a in args {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        Expr::Tuple(items) => {
            for a in items {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        Expr::EnumVariant { args, .. } => {
            for a in args {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        Expr::Range { start, end, .. } => {
            collect_closures_in_expr(start, closures, closure_counter, local_names);
            collect_closures_in_expr(end, closures, closure_counter, local_names);
        }
        Expr::Cast { expr, .. } => {
            collect_closures_in_expr(expr, closures, closure_counter, local_names);
        }
        Expr::Ref { target, .. } | Expr::Borrow { target, .. } => {
            collect_closures_in_expr(target, closures, closure_counter, local_names);
        }
        Expr::Deref(inner)
        | Expr::MemRead(inner)
        | Expr::Await(inner)
        | Expr::Join(inner)
        | Expr::Async { body: inner }
        | Expr::Spawn { body: inner } => {
            collect_closures_in_expr(inner, closures, closure_counter, local_names);
        }
        Expr::MemWrite { addr, value } => {
            collect_closures_in_expr(addr, closures, closure_counter, local_names);
            collect_closures_in_expr(value, closures, closure_counter, local_names);
        }
        Expr::MatchExpr { expr, arms } => {
            collect_closures_in_expr(expr, closures, closure_counter, local_names);
            for arm in arms {
                match &arm.body {
                    crate::ast::MatchArmBody::Expr(e) => {
                        collect_closures_in_expr(e, closures, closure_counter, local_names);
                    }
                    crate::ast::MatchArmBody::Emit(es) => {
                        for e in es {
                            collect_closures_in_expr(e, closures, closure_counter, local_names);
                        }
                    }
                }
            }
        }
        Expr::Handle { expr, handlers, .. } => {
            collect_closures_in_expr(expr, closures, closure_counter, local_names);
            for (_name, hbody) in handlers {
                collect_closures_in_expr(hbody, closures, closure_counter, local_names);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, e) in fields {
                collect_closures_in_expr(e, closures, closure_counter, local_names);
            }
        }
        Expr::Vector(items) => {
            for a in items {
                collect_closures_in_expr(a, closures, closure_counter, local_names);
            }
        }
        _ => {}
    }
}

/// Compute the free-variable capture list of a closure body, given its
/// parameter names and the enclosing scope's local variable names.
fn closure_captures(body: &crate::ast::Expr, param_names: &[String], local_names: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for name in crate::codegen_c::expr::free_vars(body) {
        if local_names.contains(&name) && !param_names.contains(&name) && seen.insert(name.clone()) {
            out.push(name);
        }
    }
    out
}

/// Mangle an LPPO procedure name into a valid C function name.
pub fn c_fn_name(name: &str) -> String {
    let mut out = String::from("lppo_fn_");
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Generate the C expression that converts `argv[index + 1]` (a `char*`) to an
/// `int64_t` value matching the declared LPPO parameter type. All LPPO values
/// are represented as `int64_t` at the ABI level; strings are `char*`
/// pointer-bits.
fn arg_conversion_expr(typ: &TypeAnnotation, index: usize, name: &str) -> String {
    let argv = format!("(int64_t)(intptr_t)argv[{}]", index + 1);
    match typ.normalized() {
        TypeAnnotation::Int64 => format!("(int64_t)lppo_rt_str_to_int({})", argv),
        TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Float32 => {
            format!("(int64_t)lppo_rt_str_to_f64({})", argv)
        }
        TypeAnnotation::Bool => format!("lppo_c_arg_bool(argv[{0}])", index + 1),
        TypeAnnotation::Str => format!("(int64_t)(intptr_t)argv[{}]", index + 1),
        TypeAnnotation::Char => format!("(int64_t)(unsigned char)argv[{0}][0]", index + 1),
        TypeAnnotation::Byte => format!("(int64_t)(unsigned char)argv[{0}][0]", index + 1),
        other => {
            format!(
                "lppo_c_arg_unsupported(\"{}\", \"{}\")",
                other.display_name(),
                name
            )
        }
    }
}

/// Emit `static` helpers used by the generated expression code.
fn emit_c_helpers(out: &mut String) {
    out.push_str("typedef struct { int64_t start; int64_t end; int64_t* env; } lppo_parfor_arg_t;\n");
    out.push_str("typedef struct { int64_t* env; int64_t id; } lppo_spawn_arg_t;\n");
    out.push_str("static void lppo_emit_sep(void) { fputc(' ', stdout); fflush(stdout); }\n");
    out.push_str("static void lppo_rt_flush_stdout(void) { fflush(stdout); }\n");
    out.push_str("static int64_t lppo_f64_to_i64(double d) { int64_t r; memcpy(&r, &d, sizeof r); return r; }\n");
    out.push_str("static double lppo_i64_to_f64(int64_t v) { double d; memcpy(&d, &v, sizeof d); return d; }\n");
    out.push_str("static int64_t lppo_i64_to_f64_bits(int64_t v) { return lppo_f64_to_i64((double)v); }\n");
    out.push_str("static int64_t lppo_norm_idx(int64_t i, int64_t n) { return i < 0 ? n + i : i; }\n");
    out.push_str(
        "static int64_t lppo_arr(int64_t n, ...) {\n\
         \x20   int64_t a = (int64_t)(intptr_t)lppo_rt_array_make(n);\n\
         \x20   va_list ap; va_start(ap, n);\n\
         \x20   for (int64_t i = 0; i < n; i++) {\n\
         \x20       int64_t tag = va_arg(ap, int64_t);\n\
         \x20       int64_t val = va_arg(ap, int64_t);\n\
         \x20       lppo_rt_array_set_tag(a, i, tag, val);\n\
         \x20   }\n\
         \x20   va_end(ap);\n\
         \x20   return a;\n\
         }\n",
    );
    out.push_str(
        "static int64_t lppo_tuple(int64_t n, ...) {\n\
         \x20   int64_t t = (int64_t)(intptr_t)lppo_rt_tuple_make(n);\n\
         \x20   va_list ap; va_start(ap, n);\n\
         \x20   for (int64_t i = 0; i < n; i++) {\n\
         \x20       int64_t tag = va_arg(ap, int64_t);\n\
         \x20       int64_t val = va_arg(ap, int64_t);\n\
         \x20       lppo_rt_object_set(t, i, tag, val);\n\
         \x20   }\n\
         \x20   va_end(ap);\n\
         \x20   return t;\n\
         }\n",
    );
    out.push_str(
        "static int64_t lppo_enum(int64_t name, int64_t variant, int64_t n, ...) {\n\
         \x20   int64_t e = (int64_t)(intptr_t)lppo_rt_enum_make(name, variant, n);\n\
         \x20   va_list ap; va_start(ap, n);\n\
         \x20   for (int64_t i = 0; i < n; i++) {\n\
         \x20       int64_t tag = va_arg(ap, int64_t);\n\
         \x20       int64_t val = va_arg(ap, int64_t);\n\
         \x20       lppo_rt_object_set(e, i, tag, val);\n\
         \x20   }\n\
         \x20   va_end(ap);\n\
         \x20   return e;\n\
         }\n",
    );
    out.push_str(
        "static int64_t lppo_struct(int64_t name, int64_t n, ...) {\n\
         \x20   int64_t s = (int64_t)(intptr_t)lppo_rt_struct_make(name, n);\n\
         \x20   va_list ap; va_start(ap, n);\n\
         \x20   for (int64_t i = 0; i < n; i++) {\n\
         \x20       int64_t fname = va_arg(ap, int64_t);\n\
         \x20       int64_t tag = va_arg(ap, int64_t);\n\
         \x20       int64_t val = va_arg(ap, int64_t);\n\
         \x20       lppo_rt_struct_set(s, i, fname, tag, val);\n\
         \x20   }\n\
         \x20   va_end(ap);\n\
         \x20   return s;\n\
         }\n",
    );
    // Spawn/join handle registry: one slot per spawned OS thread.  Used by the
    // codegen for `spawn { ... }` expressions (real pthreads) and `await`.
    out.push_str("#define LPPO_SPAWN_MAX 4096\n");
    out.push_str("typedef struct { pthread_t thread; int64_t result; int occupied; } lppo_spawn_entry_t;\n");
    out.push_str("static lppo_spawn_entry_t lppo_spawn_table[LPPO_SPAWN_MAX];\n");
    out.push_str("static pthread_mutex_t lppo_spawn_lock = PTHREAD_MUTEX_INITIALIZER;\n");
    out.push_str("\n");
    out.push_str("static int64_t lppo_spawn_reserve(void) {\n");
    out.push_str("    pthread_mutex_lock(&lppo_spawn_lock);\n");
    out.push_str("    for (int64_t i = 0; i < LPPO_SPAWN_MAX; i++) {\n");
    out.push_str("        if (!lppo_spawn_table[i].occupied) {\n");
    out.push_str("            lppo_spawn_table[i].occupied = 1;\n");
    out.push_str("            lppo_spawn_table[i].result = 0;\n");
    out.push_str("            pthread_mutex_unlock(&lppo_spawn_lock);\n");
    out.push_str("            return i;\n");
    out.push_str("        }\n");
    out.push_str("    }\n");
    out.push_str("    pthread_mutex_unlock(&lppo_spawn_lock);\n");
    out.push_str("    return -1;\n");
    out.push_str("}\n");
    out.push_str("static void lppo_spawn_store(int64_t id, int64_t result) {\n");
    out.push_str("    if (id >= 0 && id < LPPO_SPAWN_MAX && lppo_spawn_table[id].occupied)\n");
    out.push_str("        lppo_spawn_table[id].result = result;\n");
    out.push_str("}\n");
    out.push_str("static int64_t lppo_spawn_join(int64_t id) {\n");
    out.push_str("    if (id < 0 || id >= LPPO_SPAWN_MAX) return -1;\n");
    out.push_str("    pthread_t t;\n");
    out.push_str("    pthread_mutex_lock(&lppo_spawn_lock);\n");
    out.push_str("    if (!lppo_spawn_table[id].occupied) {\n");
    out.push_str("        pthread_mutex_unlock(&lppo_spawn_lock);\n");
    out.push_str("        return -1;\n");
    out.push_str("    }\n");
    out.push_str("    t = lppo_spawn_table[id].thread;\n");
    out.push_str("    pthread_mutex_unlock(&lppo_spawn_lock);\n");
    out.push_str("    pthread_join(t, NULL);\n");
    out.push_str("    pthread_mutex_lock(&lppo_spawn_lock);\n");
    out.push_str("    int64_t r = lppo_spawn_table[id].result;\n");
    out.push_str("    lppo_spawn_table[id].occupied = 0;\n");
    out.push_str("    pthread_mutex_unlock(&lppo_spawn_lock);\n");
    out.push_str("    return r;\n");
    out.push_str("}\n");
    out.push_str("\n");

    // Type-specialized static inline wrappers around the opaque runtime
    // array/math helpers. Being `static inline` lets `cc` inline them at
    // -O2/-O3, removing the call indirection on every array access.
    out.push_str("/* Type-specialized inline helpers */\n");
    out.push_str("static inline int64_t lppo_arr_len(int64_t a) { return lppo_rt_array_len(a); }\n");
    out.push_str("static inline int64_t lppo_arr_get(int64_t a, int64_t i) {\n");
    out.push_str("    return lppo_rt_array_get(a, lppo_norm_idx(i, lppo_rt_array_len(a)));\n");
    out.push_str("}\n");
    out.push_str("static inline int64_t lppo_arr_get_tag(int64_t a, int64_t i) {\n");
    out.push_str("    return lppo_rt_array_get_tag(a, lppo_norm_idx(i, lppo_rt_array_len(a)));\n");
    out.push_str("}\n");
    out.push_str("static inline void lppo_arr_set(int64_t a, int64_t i, int64_t tag, int64_t v) {\n");
    out.push_str("    (void)lppo_rt_array_set_tag(a, lppo_norm_idx(i, lppo_rt_array_len(a)), tag, v);\n");
    out.push_str("}\n");
    out.push_str("static inline int64_t lppo_arr_push(int64_t a, int64_t tag, int64_t v) {\n");
    out.push_str("    return lppo_rt_array_push_tag(a, tag, v);\n");
    out.push_str("}\n");
    out.push_str("static inline int64_t lppo_arr_pop(int64_t a) { return lppo_rt_array_pop(a); }\n");
    // Argument conversion helpers used by the generated `main` wrapper.
    out.push_str("#include <ctype.h>\n");
    out.push_str(
        "static int64_t lppo_c_arg_bool(const char* s) {\n\
         \x20   if (!s) return 0;\n\
         \x20   char buf[64];\n\
         \x20   int n = 0;\n\
         \x20   while (*s && n < (int)sizeof(buf) - 1) {\n\
         \x20       buf[n++] = (char)tolower((unsigned char)*s);\n\
         \x20       s++;\n\
         \x20   }\n\
         \x20   buf[n] = '\\0';\n\
         \x20   return !strcmp(buf, \"true\") || !strcmp(buf, \"1\") || !strcmp(buf, \"yes\") || !strcmp(buf, \"y\");\n\
         }\n",
    );
    out.push_str(
        "static void lppo_c_arg_unsupported(const char* typ, const char* name) {\n\
         \x20   fprintf(stderr, \"error: unsupported program argument type '%s' for parameter '%s'\\n\", typ, name);\n\
         \x20   exit(1);\n\
         }\n",
    );
    out.push_str("\n");
}

/// Parameter declaration list for a lifted closure function: captures first,
/// then the closure's own parameters.
fn closure_param_decls(cl: &ClosureInfo) -> String {
    let caps: Vec<String> = cl
        .captures
        .iter()
        .enumerate()
        .map(|(i, _)| format!("int64_t cap{}", i))
        .collect();
    let params: Vec<String> = cl
        .params
        .iter()
        .enumerate()
        .map(|(i, _)| format!("int64_t p{}", i))
        .collect();
    caps.into_iter().chain(params).collect::<Vec<_>>().join(", ")
}

/// Emit a lifted closure function `static int64_t lppo_closure_<index>(cap0.., p0..) -> int64_t`.
/// Captures are passed as leading `int64_t` arguments, followed by the closure
/// parameters. The body is codegen'd with locals mapping capture/param names to
/// those argument names.
fn emit_closure_function(
    cl: &ClosureInfo,
    string_indices: &std::collections::HashMap<String, usize>,
    proc_return_types: &std::collections::HashMap<String, crate::ast::TypeAnnotation>,
    procedures: &HashMap<String, ProcedureBody>,
    closures: &mut Vec<ClosureInfo>,
    closure_counter: &mut i64,
    spawn_helpers: &mut Vec<String>,
) -> Result<String, String> {
    use std::collections::HashMap;
    let ClosureInfo { index, params, captures, body } = cl;
    let mut locals: HashMap<String, String> = HashMap::new();
    let mut var_tags: HashMap<String, i64> = HashMap::new();
    for (i, name) in captures.iter().enumerate() {
        let cname = format!("cap{}", i);
        locals.insert(name.clone(), cname.clone());
        var_tags.insert(name.clone(), crate::codegen_c::TAG_INT);
    }
    for (i, name) in params.iter().enumerate() {
        let cname = format!("p{}", i);
        locals.insert(name.clone(), cname.clone());
        var_tags.insert(name.clone(), crate::codegen_c::TAG_INT);
    }
    let param_decls: Vec<String> = captures
        .iter()
        .enumerate()
        .map(|(i, _)| format!("int64_t cap{}", i))
        .chain(params.iter().enumerate().map(|(i, _)| format!("int64_t p{}", i)))
        .collect();
    let body_code = codegen_expr(body, &locals, &var_tags, string_indices, proc_return_types, procedures, closures, closure_counter, spawn_helpers)?;
    Ok(format!(
        "static int64_t lppo_closure_{}({}) {{\n  return {};\n}}\n",
        index,
        param_decls.join(", "),
        body_code
    ))
}

/// Declare all runtime built-in functions as C declarations.
fn declare_builtins_c(out: &mut String) {
    let builtins: &[(&str, &[&str], &str)] = &[
        ("lppo_rt_print_value", &["int64_t", "int64_t"], "void"),
        ("lppo_rt_print_newline", &[], "void"),
        ("lppo_rt_tui_init", &[], "void"),
        ("lppo_rt_tui_end", &[], "void"),
        ("lppo_rt_tui_clear", &[], "void"),
        ("lppo_rt_tui_move", &["int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_put", &["int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_puts", &["int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_cls", &["int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_box", &["int64_t", "int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_title", &["int64_t"], "void"),
        ("lppo_rt_tui_style", &["int64_t"], "void"),
        ("lppo_rt_tui_reset", &[], "void"),
        ("lppo_rt_tui_progress", &["int64_t", "int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_size", &[], "int64_t"),
        ("lppo_rt_tui_dim", &["int64_t"], "void"),
        ("lppo_rt_tui_italic", &["int64_t"], "void"),
        ("lppo_rt_tui_blink", &["int64_t"], "void"),
        ("lppo_rt_tui_rgb", &["int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_rgb_bg", &["int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_tui_256", &["int64_t"], "void"),
        ("lppo_rt_tui_save_cursor", &[], "void"),
        ("lppo_rt_tui_restore_cursor", &[], "void"),
        ("lppo_rt_tui_clear_line", &[], "void"),
        ("lppo_rt_tui_fg", &["int64_t"], "void"),
        ("lppo_rt_tui_bold", &["int64_t"], "void"),
        ("lppo_rt_tui_underline", &["int64_t"], "void"),
        ("lppo_rt_tui_hide_cursor", &[], "void"),
        ("lppo_rt_tui_show_cursor", &[], "void"),
        ("lppo_rt_tui_refresh", &[], "void"),
        ("lppo_rt_input", &["int64_t", "char*"], "int64_t"),
        ("lppo_rt_alloc", &["int64_t"], "int64_t"),
        ("lppo_rt_dealloc", &["int64_t"], "void"),
        ("lppo_rt_array_make", &["int64_t"], "int64_t"),
        ("lppo_rt_array_get", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_set", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_set_tag", &["int64_t", "int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_get_tag", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_push", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_push_tag", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_array_pop", &["int64_t"], "int64_t"),
        ("lppo_rt_array_len", &["int64_t"], "int64_t"),
        ("lppo_rt_abs", &["int64_t"], "int64_t"),
        ("lppo_rt_min", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_max", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_pow", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_sqrt", &["int64_t"], "int64_t"),
        ("lppo_rt_abs_f64", &["int64_t"], "int64_t"),
        ("lppo_rt_min_f64", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_max_f64", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_pow_f64", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_int_to_f64", &["int64_t"], "int64_t"),
        ("lppo_rt_f64_to_int", &["int64_t"], "int64_t"),
        ("lppo_rt_sigfigs", &["int64_t"], "int64_t"),
        ("lppo_rt_dec_from_int", &["int64_t"], "int64_t"),
        ("lppo_rt_dec_abs", &["int64_t"], "int64_t"),
        ("lppo_rt_dec_neg", &["int64_t"], "int64_t"),
        ("lppo_rt_dec_add", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_sub", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_mul", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_div", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_mod", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_eq", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_ne", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_lt", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_le", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_gt", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_dec_ge", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_concat", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_int_to_str", &["int64_t"], "int64_t"),
        ("lppo_rt_str_to_int", &["int64_t"], "int64_t"),
        ("lppo_rt_str_to_f64", &["int64_t"], "int64_t"),
        ("lppo_rt_str_eq", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_cmp", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_len", &["int64_t"], "int64_t"),
        ("lppo_rt_str_upper", &["int64_t"], "int64_t"),
        ("lppo_rt_str_lower", &["int64_t"], "int64_t"),
        ("lppo_rt_str_trim", &["int64_t"], "int64_t"),
        ("lppo_rt_strip_num", &["int64_t"], "int64_t"),
        ("lppo_rt_strip_let", &["int64_t"], "int64_t"),
        ("lppo_rt_strip_spec", &["int64_t"], "int64_t"),
        ("lppo_rt_str_split", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_contains", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_starts_with", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_ends_with", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_find", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_replace", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_slice", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_repeat", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_pad_left", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_str_pad_right", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_value_to_string", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_eval", &["int64_t"], "int64_t"),
        ("lppo_rt_either", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_random", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_json_parse", &["int64_t"], "int64_t"),
        ("lppo_rt_json_stringify", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_system", &["int64_t"], "int64_t"),
        ("lppo_rt_color", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_clock_ns", &[], "int64_t"),
        ("lppo_rt_time_ns", &[], "int64_t"),
        ("lppo_rt_range", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_read_file", &["int64_t"], "int64_t"),
        ("lppo_rt_write_file", &["int64_t", "int64_t"], "int32_t"),
        ("lppo_rt_append_file", &["int64_t", "int64_t"], "int32_t"),
        ("lppo_rt_file_exists", &["int64_t"], "int32_t"),
        ("lppo_rt_delete_file", &["int64_t"], "int32_t"),
        // OS / environment built-ins.
        ("lppo_rt_env_get", &["int64_t"], "int64_t"),
        ("lppo_rt_env_set", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_env_vars", &[], "int64_t"),
        ("lppo_rt_proc_exit", &["int64_t"], "void"),
        ("lppo_rt_proc_args", &[], "int64_t"),
        ("lppo_rt_proc_id", &[], "int64_t"),
        ("lppo_rt_sys_info", &[], "int64_t"),
        // Filesystem path manipulation built-ins.
        ("lppo_rt_path_join", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_path_dirname", &["int64_t"], "int64_t"),
        ("lppo_rt_path_basename", &["int64_t"], "int64_t"),
        ("lppo_rt_path_split", &["int64_t"], "int64_t"),
        ("lppo_rt_path_is_dir", &["int64_t"], "int64_t"),
        ("lppo_rt_path_exists", &["int64_t"], "int64_t"),
        // Date/time built-ins.
        ("lppo_rt_time_now", &[], "int64_t"),
        ("lppo_rt_time_format", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_time_utc", &[], "int64_t"),
        // Cryptography built-ins.
        ("lppo_rt_crypto_sha256", &["int64_t"], "int64_t"),
        ("lppo_rt_crypto_sha512", &["int64_t"], "int64_t"),
        ("lppo_rt_crypto_hmac_sha256", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_crypto_random_bytes", &["int64_t"], "int64_t"),
        ("lppo_rt_pool_alloc", &["int64_t"], "int64_t"),
        ("lppo_rt_pool_free", &["int64_t"], "int64_t"),
        ("lppo_rt_pool_used", &[], "int64_t"),
        ("lppo_rt_panic", &["int64_t"], "void"),
        ("lppo_rt_volatile_read", &["int64_t"], "int64_t"),
        ("lppo_rt_volatile_write", &["int64_t", "int64_t"], "void"),
        ("lppo_rt_addr_of", &["int64_t"], "int64_t"),
        ("lppo_rt_ptr_read", &["int64_t"], "int64_t"),
        ("lppo_rt_ptr_write", &["int64_t", "int64_t"], "void"),
        ("lppo_rt_ptr_offset", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_inline_asm", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_map_new", &[], "int64_t"),
        ("lppo_rt_map_insert", &["int64_t", "int64_t", "int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_map_get", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_map_get_tag", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_map_len", &["int64_t"], "int64_t"),
        ("lppo_rt_map_remove", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_map_keys", &["int64_t"], "int64_t"),
        ("lppo_rt_map_values", &["int64_t"], "int64_t"),
        ("lppo_rt_tuple_make", &["int64_t"], "int64_t"),
        ("lppo_rt_tuple_get", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_tuple_get_tag", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_enum_make", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_enum_tag", &["int64_t"], "int64_t"),
        ("lppo_rt_enum_variant", &["int64_t"], "int64_t"),
        ("lppo_rt_enum_get", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_enum_get_tag", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_object_set", &["int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_struct_make", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_struct_set", &["int64_t", "int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_struct_get", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_struct_get_tag", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_set_new", &[], "int64_t"),
        ("lppo_rt_set_insert", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_set_contains", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_set_remove", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_set_len", &["int64_t"], "int64_t"),
        ("lppo_rt_set_to_array", &["int64_t"], "int64_t"),
        ("lppo_rt_fn_make", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_fn_set_capture", &["int64_t", "int64_t", "int64_t", "int64_t"], "void"),
        ("lppo_rt_fn_index", &["int64_t"], "int64_t"),
        ("lppo_rt_fn_capture", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_splat", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_add", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_sub", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_mul", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_div", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_extract", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_insert", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_shuffle", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_simd_reduce", &["int64_t", "int64_t"], "int64_t"),
        // Typed vector built-ins.
        ("lppo_rt_vadd", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmul", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vsub", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vdiv", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmin", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmax", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vsqrt", &["int64_t"], "int64_t"),
        ("lppo_rt_vaddf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmulf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vsubf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vdivf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vminf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmaxf", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vsqrtf", &["int64_t"], "int64_t"),
        ("lppo_rt_vcmp", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vcmpf", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vmask", &["int64_t"], "int64_t"),
        ("lppo_rt_vselect", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vextract", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_vinsert", &["int64_t", "int64_t", "int64_t"], "int64_t"),
        // Native floating-point math built-ins.
        ("lppo_rt_sqrt_f32", &["int64_t"], "int64_t"),
        ("lppo_rt_sqrt_f64", &["int64_t"], "int64_t"),
        ("lppo_rt_floor", &["int64_t"], "int64_t"),
        ("lppo_rt_ceil", &["int64_t"], "int64_t"),
        ("lppo_rt_round", &["int64_t"], "int64_t"),
        ("lppo_rt_round_places", &["int64_t", "int64_t"], "int64_t"),
        ("lppo_rt_sin", &["int64_t"], "int64_t"),
        ("lppo_rt_cos", &["int64_t"], "int64_t"),
        ("lppo_rt_fma", &["int64_t", "int64_t", "int64_t"], "int64_t"),
    ];

    for (name, param_types, ret_type) in builtins {
        let param_str = if param_types.is_empty() {
            "void".to_string()
        } else {
            param_types.join(", ")
        };
        out.push_str(&format!("extern {} {}({});\n", ret_type, name, param_str));
    }
    out.push_str("\n");
}

/// Return the C type string for a procedure return type.
#[allow(dead_code)]
fn call_return_type(
    name: &str,
    proc_return_types: &HashMap<String, TypeAnnotation>,
) -> &'static str {
    // User procedure return types take priority
    if let Some(ta) = proc_return_types.get(name) {
        match ta {
            TypeAnnotation::Void => "void",
            _ => "int64_t",
        }
    } else {
        // Built-in functions all return i64
        "int64_t"
    }
}

/// Return the C argument types for a built-in function call.
/// All args are int64_t (pointers are ptrtoint'd to i64).
#[allow(dead_code)]
fn call_arg_types(name: &str) -> Vec<&'static str> {
    // All args are int64_t (strings are ptrtoint'd to i64).
    // Pointer args are inttoptr'd in codegen.
    match name {
        "lppo_rt_print_value" => vec!["int64_t", "int64_t"],
        "lppo_rt_print_newline" => vec![],
        "lppo_rt_input" => vec!["int64_t", "int64_t"],
        "lppo_rt_alloc" => vec!["int64_t"],
        "lppo_rt_dealloc" => vec!["int64_t"],
        "lppo_rt_array_make" => vec!["int64_t"],
        "lppo_rt_array_get" => vec!["int64_t", "int64_t"],
        "lppo_rt_array_set" => vec!["int64_t", "int64_t", "int64_t"],
        "lppo_rt_array_push" => vec!["int64_t", "int64_t"],
        "lppo_rt_array_pop" => vec!["int64_t"],
        "lppo_rt_array_len" => vec!["int64_t"],
        "lppo_rt_abs" => vec!["int64_t"],
        "lppo_rt_min" => vec!["int64_t", "int64_t"],
        "lppo_rt_max" => vec!["int64_t", "int64_t"],
        "lppo_rt_pow" => vec!["int64_t", "int64_t"],
        "lppo_rt_sqrt" => vec!["int64_t"],
        "lppo_rt_str_concat" => vec!["int64_t", "int64_t"],
        "lppo_rt_int_to_str" => vec!["int64_t"],
        "lppo_rt_str_to_int" => vec!["int64_t"],
        "lppo_rt_str_to_f64" => vec!["int64_t"],
        "lppo_rt_str_len" => vec!["int64_t"],
        "lppo_rt_str_upper" => vec!["int64_t"],
        "lppo_rt_str_lower" => vec!["int64_t"],
        "lppo_rt_str_trim" => vec!["int64_t"],
        "lppo_rt_strip_num" => vec!["int64_t"],
        "lppo_rt_strip_let" => vec!["int64_t"],
        "lppo_rt_strip_spec" => vec!["int64_t"],
        "lppo_rt_str_split" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_contains" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_starts_with" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_ends_with" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_find" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_replace" => vec!["int64_t", "int64_t", "int64_t"],
        "lppo_rt_str_slice" => vec!["int64_t", "int64_t", "int64_t"],
        "lppo_rt_str_repeat" => vec!["int64_t", "int64_t"],
        "lppo_rt_str_pad_left" => vec!["int64_t", "int64_t", "int64_t"],
        "lppo_rt_str_pad_right" => vec!["int64_t", "int64_t", "int64_t"],
        "lppo_rt_eval" => vec!["int64_t"],
        "lppo_rt_either" => vec!["int64_t", "int64_t"],
        "lppo_rt_random" => vec!["int64_t", "int64_t"],
        "lppo_rt_json_parse" => vec!["int64_t"],
        "lppo_rt_json_stringify" => vec!["int64_t", "int64_t"],
        "lppo_rt_system" => vec!["int64_t"],
        "lppo_rt_color" => vec!["int64_t", "int64_t"],
        "lppo_rt_read_file" => vec!["int64_t"],
        "lppo_rt_write_file" => vec!["int64_t", "int64_t"],
        "lppo_rt_append_file" => vec!["int64_t", "int64_t"],
        "lppo_rt_file_exists" => vec!["int64_t"],
        "lppo_rt_delete_file" => vec!["int64_t"],
        // OS / environment built-ins.
        "lppo_rt_env_get" => vec!["int64_t"],
        "lppo_rt_env_set" => vec!["int64_t", "int64_t"],
        "lppo_rt_env_vars" => vec![],
        "lppo_rt_proc_exit" => vec!["int64_t"],
        "lppo_rt_proc_args" => vec![],
        "lppo_rt_proc_id" => vec![],
        "lppo_rt_sys_info" => vec![],
        // Filesystem path manipulation built-ins.
        "lppo_rt_path_join" => vec!["int64_t", "int64_t"],
        "lppo_rt_path_dirname" => vec!["int64_t"],
        "lppo_rt_path_basename" => vec!["int64_t"],
        "lppo_rt_path_split" => vec!["int64_t"],
        "lppo_rt_path_is_dir" => vec!["int64_t"],
        "lppo_rt_path_exists" => vec!["int64_t"],
        // Date/time built-ins.
        "lppo_rt_time_now" => vec![],
        "lppo_rt_time_format" => vec!["int64_t", "int64_t"],
        "lppo_rt_time_utc" => vec![],
        // Cryptography built-ins.
        "lppo_rt_crypto_sha256" => vec!["int64_t"],
        "lppo_rt_crypto_sha512" => vec!["int64_t"],
        "lppo_rt_crypto_hmac_sha256" => vec!["int64_t", "int64_t"],
        "lppo_rt_crypto_random_bytes" => vec!["int64_t"],
        "lppo_rt_pool_alloc" => vec!["int64_t"],
        "lppo_rt_pool_free" => vec!["int64_t"],
        "lppo_rt_pool_used" => vec![],
        "lppo_rt_panic" => vec!["int64_t"],
        "lppo_rt_volatile_read" => vec!["int64_t"],
        "lppo_rt_volatile_write" => vec!["int64_t", "int64_t"],
        "lppo_rt_addr_of" => vec!["int64_t"],
        "lppo_rt_ptr_read" => vec!["int64_t"],
        "lppo_rt_ptr_write" => vec!["int64_t", "int64_t"],
        "lppo_rt_ptr_offset" => vec!["int64_t", "int64_t"],
        _ => vec![],
    }
}

/// Map LPPO source-level built-in names to runtime extern names.
fn builtin_func_name(name: &str) -> &str {
    match name {
        "println" | "print" | "eprintln" => "lppo_rt_print_value",
        "abs" => "lppo_rt_abs",
        "min" => "lppo_rt_min",
        "max" => "lppo_rt_max",
        "pow" => "lppo_rt_pow",
        "sqrt" => "lppo_rt_sqrt",
        "abs_f64" => "lppo_rt_abs_f64",
        "min_f64" => "lppo_rt_min_f64",
        "max_f64" => "lppo_rt_max_f64",
        "pow_f64" => "lppo_rt_pow_f64",
        "int_to_f64" => "lppo_rt_int_to_f64",
        "f64_to_int" => "lppo_rt_f64_to_int",
        "sigfigs" => "lppo_rt_sigfigs",
        "str_concat" => "lppo_rt_str_concat",
        "int_to_str" => "lppo_rt_int_to_str",
        "str_to_int" => "lppo_rt_str_to_int",
        "str_to_f64" => "lppo_rt_str_to_f64",
        "str_len" => "lppo_rt_str_len",
        "str_upper" => "lppo_rt_str_upper",
        "str_lower" => "lppo_rt_str_lower",
        "str_trim" => "lppo_rt_str_trim",
        "strip_num" => "lppo_rt_strip_num",
        "strip_let" => "lppo_rt_strip_let",
        "strip_spec" => "lppo_rt_strip_spec",
        "str_split" => "lppo_rt_str_split",
        "str_contains" => "lppo_rt_str_contains",
        "str_starts_with" => "lppo_rt_str_starts_with",
        "str_ends_with" => "lppo_rt_str_ends_with",
        "str_find" => "lppo_rt_str_find",
        "str_replace" => "lppo_rt_str_replace",
        "str_slice" => "lppo_rt_str_slice",
        "str_repeat" => "lppo_rt_str_repeat",
        "str_pad_left" => "lppo_rt_str_pad_left",
        "str_pad_right" => "lppo_rt_str_pad_right",
        "eval" => "lppo_rt_eval",
        "either" => "lppo_rt_either",
        "random" => "lppo_rt_random",
        "json_parse" => "lppo_rt_json_parse",
        "json_stringify" => "lppo_rt_json_stringify",
        "system" => "lppo_rt_system",
        "color" => "lppo_rt_color",
        "read_file" => "lppo_rt_read_file",
        "write_file" => "lppo_rt_write_file",
        "append_file" => "lppo_rt_append_file",
        "file_exists" => "lppo_rt_file_exists",
        "delete_file" => "lppo_rt_delete_file",
        // OS / environment built-ins.
        "env_get" => "lppo_rt_env_get",
        "env_set" => "lppo_rt_env_set",
        "env_vars" => "lppo_rt_env_vars",
        "proc_exit" => "lppo_rt_proc_exit",
        "proc_args" => "lppo_rt_proc_args",
        "proc_id" => "lppo_rt_proc_id",
        "sys_info" => "lppo_rt_sys_info",
        "path_join" => "lppo_rt_path_join",
        "path_dirname" => "lppo_rt_path_dirname",
        "path_basename" => "lppo_rt_path_basename",
        "path_split" => "lppo_rt_path_split",
        "path_is_dir" => "lppo_rt_path_is_dir",
        "path_exists" => "lppo_rt_path_exists",
        "time_now" => "lppo_rt_time_now",
        "time_format" => "lppo_rt_time_format",
        "time_utc" => "lppo_rt_time_utc",
        "crypto_sha256" => "lppo_rt_crypto_sha256",
        "crypto_sha512" => "lppo_rt_crypto_sha512",
        "crypto_hmac_sha256" => "lppo_rt_crypto_hmac_sha256",
        "crypto_random_bytes" => "lppo_rt_crypto_random_bytes",
        "pool_alloc" => "lppo_rt_pool_alloc",
        "pool_free" => "lppo_rt_pool_free",
        "pool_used" => "lppo_rt_pool_used",
        "vec_new" => "lppo_rt_array_make",
        "map_new" => "lppo_rt_map_new",
        "map_insert" => "lppo_rt_map_insert",
        "map_get" => "lppo_rt_map_get",
        "map_len" => "lppo_rt_map_len",
        "map_remove" => "lppo_rt_map_remove",
        "map_keys" => "lppo_rt_map_keys",
        "map_values" => "lppo_rt_map_values",
        "set_new" => "lppo_rt_set_new",
        "set_insert" => "lppo_rt_set_insert",
        "set_contains" => "lppo_rt_set_contains",
        "set_remove" => "lppo_rt_set_remove",
        "set_len" => "lppo_rt_set_len",
        "set_to_array" | "set_items" => "lppo_rt_set_to_array",
        "tuple_new" => "lppo_rt_tuple_make",
        "tuple_get" => "lppo_rt_tuple_get",
        "enum_tag" => "lppo_rt_enum_tag",
        "enum_variant" => "lppo_rt_enum_variant",
        "enum_get" => "lppo_rt_enum_get",
        "struct_field" => "lppo_rt_struct_get",
        "vec_push" => "lppo_rt_array_push",
        "vec_pop" => "lppo_rt_array_pop",
        "vec_len" => "lppo_rt_array_len",
        "vec_get" => "lppo_rt_array_get",
        "vec_set" => "lppo_rt_array_set",
        "simd_splat" => "lppo_rt_simd_splat",
        "simd_add" => "lppo_rt_simd_add",
        "simd_sub" => "lppo_rt_simd_sub",
        "simd_mul" => "lppo_rt_simd_mul",
        "simd_div" => "lppo_rt_simd_div",
        "simd_extract" => "lppo_rt_simd_extract",
        "simd_insert" => "lppo_rt_simd_insert",
        "simd_shuffle" => "lppo_rt_simd_shuffle",
        "simd_reduce" => "lppo_rt_simd_reduce",
        // Typed vector built-ins.
        "vadd" => "lppo_rt_vadd",
        "vmul" => "lppo_rt_vmul",
        "vsub" => "lppo_rt_vsub",
        "vdiv" => "lppo_rt_vdiv",
        "vmin" => "lppo_rt_vmin",
        "vmax" => "lppo_rt_vmax",
        "vsqrt" => "lppo_rt_vsqrt",
        "vaddf" => "lppo_rt_vaddf",
        "vmulf" => "lppo_rt_vmulf",
        "vsubf" => "lppo_rt_vsubf",
        "vdivf" => "lppo_rt_vdivf",
        "vminf" => "lppo_rt_vminf",
        "vmaxf" => "lppo_rt_vmaxf",
        "vsqrtf" => "lppo_rt_vsqrtf",
        "vcmp" => "lppo_rt_vcmp",
        "vcmpf" => "lppo_rt_vcmpf",
        "vmask" => "lppo_rt_vmask",
        "vselect" => "lppo_rt_vselect",
        "vextract" => "lppo_rt_vextract",
        "vinsert" => "lppo_rt_vinsert",
        // Native floating-point math built-ins.
        "sqrt_f32" => "lppo_rt_sqrt_f32",
        "sqrt_f64" => "lppo_rt_sqrt_f64",
        "floor" => "lppo_rt_floor",
        "ceil" => "lppo_rt_ceil",
        "round" => "lppo_rt_round",
        "sin" => "lppo_rt_sin",
        "cos" => "lppo_rt_cos",
        "fma" => "lppo_rt_fma",
        "tui_init" => "lppo_rt_tui_init",
        "tui_end" => "lppo_rt_tui_end",
        "tui_clear" => "lppo_rt_tui_clear",
        "tui_move" => "lppo_rt_tui_move",
        "tui_put" => "lppo_rt_tui_put",
        "tui_puts" => "lppo_rt_tui_puts",
        "tui_cls" => "lppo_rt_tui_cls",
        "tui_box" => "lppo_rt_tui_box",
        "tui_title" => "lppo_rt_tui_title",
        "tui_style" => "lppo_rt_tui_style",
        "tui_reset" => "lppo_rt_tui_reset",
        "tui_progress" => "lppo_rt_tui_progress",
        "tui_size" => "lppo_rt_tui_size",
        "tui_dim" => "lppo_rt_tui_dim",
        "tui_italic" => "lppo_rt_tui_italic",
        "tui_blink" => "lppo_rt_tui_blink",
        "tui_rgb" => "lppo_rt_tui_rgb",
        "tui_rgb_bg" => "lppo_rt_tui_rgb_bg",
        "tui_256" => "lppo_rt_tui_256",
        "tui_save_cursor" => "lppo_rt_tui_save_cursor",
        "tui_restore_cursor" => "lppo_rt_tui_restore_cursor",
        "tui_clear_line" => "lppo_rt_tui_clear_line",
        "clock_ns" => "lppo_rt_clock_ns",
        "time_ns" => "lppo_rt_time_ns",
        "tui_fg" => "lppo_rt_tui_fg",
        "tui_bold" => "lppo_rt_tui_bold",
        "tui_underline" => "lppo_rt_tui_underline",
        "tui_hide_cursor" => "lppo_rt_tui_hide_cursor",
        "tui_show_cursor" => "lppo_rt_tui_show_cursor",
        "tui_refresh" => "lppo_rt_tui_refresh",
        "volatile_read" => "lppo_rt_volatile_read",
        "volatile_write" => "lppo_rt_volatile_write",
        "inline_asm" => "lppo_rt_inline_asm",
        "addr_of" => "lppo_rt_addr_of",
        "ptr_read" => "lppo_rt_ptr_read",
        "ptr_write" => "lppo_rt_ptr_write",
        "ptr_offset" => "lppo_rt_ptr_offset",
        _ => name,
    }
}

/// Type tag constants (match `lppo_rt_print_value` ABI).
const TAG_INT: i64 = 0;
const TAG_FLOAT: i64 = 1;
const TAG_BOOL: i64 = 2;
const TAG_STR: i64 = 3;
const TAG_ARRAY: i64 = 4;
const TAG_CHAR: i64 = 5;
const TAG_BYTE: i64 = 6;
const TAG_TUPLE: i64 = 7;
const TAG_MAP: i64 = 8;
const TAG_SET: i64 = 9;
const TAG_STRUCT: i64 = 10;
const TAG_ENUM: i64 = 11;
const TAG_FN: i64 = 12;
const TAG_JSON: i64 = 13;
const TAG_DECIMAL: i64 = 16;
const TAG_DYN: i64 = 14;
const TAG_VECTOR: i64 = 15;
