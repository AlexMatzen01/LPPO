//! Statement / Operation -> C code.
//!
//! Translates `crate::runtime::Operation` variants into plain C statements.
//! All LPPO values are `int64_t` at the C level, so loops and branches map
//! directly onto C `if` / `while` / `for (;;)` constructs.

use crate::ast::{Expr, LoopHint, MemoryLocation, TypeAnnotation};
use crate::codegen_c::expr::{codegen_expr, expr_tag, size_of_type};
use crate::codegen_c::proc::collect_locals;
use crate::codegen_c::{
    builtin_func_name, resolve_callee, ClosureInfo, TAG_ARRAY, TAG_BOOL, TAG_BYTE, TAG_CHAR,
    TAG_DECIMAL, TAG_DYN, TAG_ENUM, TAG_FLOAT, TAG_INT, TAG_JSON, TAG_MAP, TAG_SET, TAG_STR,
    TAG_STRUCT, TAG_VECTOR,
};
use crate::runtime::{Operation, ProcedureBody};
use std::collections::{HashMap, HashSet};

/// Codegen state shared across a single procedure body.
pub struct Ctx<'a> {
    /// LPPO source name -> C variable name.
    pub locals: HashMap<String, String>,
    /// Print tag for each local (TAG_INT, TAG_STR, TAG_ARRAY, ...).
    pub var_tags: HashMap<String, i64>,
    pub label_counter: i64,
    pub string_indices: &'a HashMap<String, usize>,
    pub proc_return_types: &'a HashMap<String, TypeAnnotation>,
    pub procedures: &'a HashMap<String, ProcedureBody>,
    pub return_type: &'a str,
    /// Array variables whose elements are strings.
    pub str_arrays: HashMap<String, bool>,
    /// Discovered closures (index, params, captures, body) during this procedure.
    pub closures: &'a mut Vec<ClosureInfo>,
    /// Next closure index to assign (shared across all procedures).
    pub closure_counter: &'a mut i64,
    /// Parallel-for helper function code (file scope) discovered during this procedure.
    pub parfor_helpers: &'a mut Vec<String>,
    /// Spawn helper function code (file scope) discovered during this procedure.
    pub spawn_helpers: &'a mut Vec<String>,
}

impl<'a> Ctx<'a> {
    pub fn next_label(&mut self, prefix: &str) -> String {
        self.label_counter += 1;
        format!("{}{}", prefix, self.label_counter)
    }

    fn expr(&mut self, expr: &Expr) -> Result<String, String> {
        codegen_expr(
            expr,
            &self.locals,
            &self.var_tags,
            self.string_indices,
            self.proc_return_types,
            self.procedures,
            self.closures,
            self.closure_counter,
            self.spawn_helpers,
        )
    }
}

/// Map a LPPO identifier to a safe C identifier.
pub fn c_ident(name: &str) -> String {
    let mut out = String::from("v_");
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.len() > 1 && out.as_bytes()[2].is_ascii_digit() {
        out.insert_str(2, "_");
    }
    out
}

/// Emit a single Operation as C statements into `out`.
pub fn codegen_operation(
    op: &Operation,
    ctx: &mut Ctx<'_>,
    out: &mut String,
) -> Result<(), String> {
    match op {
        Operation::Nop => Ok(()),

        Operation::Let(name, expr) => {
            let cname = match ctx.locals.get(name) {
                Some(c) => c.clone(),
                None => {
                    let c = c_ident(name);
                    ctx.locals.insert(name.clone(), c.clone());
                    out.push_str(&format!("  int64_t {} = 0;\n", c));
                    c
                }
            };
            let val = ctx.expr(expr)?;
            out.push_str(&format!("  {} = {};\n", cname, val));
            let tag = infer_tag(expr, ctx);
            ctx.var_tags.insert(name.clone(), tag);
            let is_str_arr = is_str_array_expr(expr, ctx);
            ctx.str_arrays.insert(name.clone(), is_str_arr);
            Ok(())
        }

        Operation::CompoundAssignment { target, op, value } => {
            let cname = match ctx.locals.get(target) {
                Some(c) => c.clone(),
                None => {
                    let c = c_ident(target);
                    ctx.locals.insert(target.clone(), c.clone());
                    out.push_str(&format!("  int64_t {} = 0;\n", c));
                    c
                }
            };
            let rval = ctx.expr(value)?;
            let c_op = match op {
                crate::ast::AssignmentOp::AddEq => "+",
                crate::ast::AssignmentOp::SubEq => "-",
                crate::ast::AssignmentOp::MulEq => "*",
                crate::ast::AssignmentOp::DivEq => "/",
                crate::ast::AssignmentOp::ModEq => "%",
                crate::ast::AssignmentOp::BitAndEq => "&",
                crate::ast::AssignmentOp::BitOrEq => "|",
                crate::ast::AssignmentOp::BitXorEq => "^",
                crate::ast::AssignmentOp::LShiftEq => "<<",
                crate::ast::AssignmentOp::RShiftEq => ">>",
                crate::ast::AssignmentOp::PowEq => {
                    out.push_str(&format!(
                        "  {} = lppo_rt_pow({}, {});\n",
                        cname, cname, rval
                    ));
                    return Ok(());
                }
                crate::ast::AssignmentOp::Assign => "=",
            };
            out.push_str(&format!("  {} = {} {} {};\n", cname, cname, c_op, rval));
            Ok(())
        }

        Operation::Emit(exprs) => {
            for (i, expr) in exprs.iter().enumerate() {
                if i > 0 {
                    out.push_str("  lppo_emit_sep();\n");
                }
                emit_print(ctx, expr, out)?;
            }
            out.push_str("  lppo_rt_print_newline();\n");
            Ok(())
        }

        Operation::Parallel(exprs) => {
            for (i, expr) in exprs.iter().enumerate() {
                if i > 0 {
                    out.push_str("  lppo_emit_sep();\n");
                }
                emit_print(ctx, expr, out)?;
            }
            out.push_str("  lppo_rt_print_newline();\n");
            Ok(())
        }

        Operation::Call(name, args) => {
            let raw = if let Some(n) = name.strip_prefix("self::") {
                n.to_string()
            } else {
                name.clone()
            };
            if matches!(raw.as_str(), "print" | "println" | "eprintln") {
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str("  lppo_emit_sep();\n");
                    }
                    emit_print(ctx, arg, out)?;
                }
                if raw != "print" {
                    out.push_str("  lppo_rt_print_newline();\n");
                }
                return Ok(());
            }
            let mut arg_vals = Vec::new();
            for arg in args {
                arg_vals.push(ctx.expr(arg)?);
            }
            let is_user = ctx.proc_return_types.contains_key(&raw);
            // Fill omitted trailing arguments with their default values so the
            // fixed-arity C function always receives every parameter.
            if is_user {
                if let Some(body) = ctx.procedures.get(&raw) {
                    for (idx, (_, _, default)) in body.params.iter().enumerate().skip(arg_vals.len()) {
                        let default = default.clone().ok_or_else(|| {
                            format!(
                                "missing argument {} to user procedure '{}' and no default value",
                                idx + 1,
                                raw
                            )
                        })?;
                        arg_vals.push(ctx.expr(&default)?);
                    }
                }
            }
            let arg_str = arg_vals.join(", ");
            let cname = if is_user {
                crate::codegen_c::c_fn_name(&raw)
            } else {
                builtin_func_name(&raw).to_string()
            };
            if is_user {
                out.push_str(&format!("  {}({});\n", cname, arg_str));
            } else {
                out.push_str(&format!("  (void){}({});\n", cname, arg_str));
            }
            Ok(())
        }

        Operation::ExprStatement(expr) => {
            let val = ctx.expr(expr)?;
            out.push_str(&format!("  (void)({});\n", val));
            Ok(())
        }

        Operation::Return(opt_expr) => {
            if ctx.return_type == "void" {
                if let Some(e) = opt_expr {
                    let _ = ctx.expr(e)?;
                }
                out.push_str("  return;\n");
            } else {
                let val = match opt_expr {
                    Some(e) => ctx.expr(e)?,
                    None => "0".to_string(),
                };
                out.push_str(&format!("  return {};\n", val));
            }
            Ok(())
        }

        Operation::Input { var, typ, prompt } => {
            let cname = ctx.ensure_local(var, out);
            if let Some(p) = prompt {
                let pv = ctx.expr(p)?;
                out.push_str(&format!(
                    "  lppo_rt_print_value({}, {});\n",
                    TAG_STR, pv
                ));
                out.push_str("  lppo_rt_print_value(3, (int64_t)(intptr_t)\" \");\n");
                out.push_str("  lppo_rt_flush_stdout();\n");
            }
            let tag = match typ {
                TypeAnnotation::Bool => 2,
                TypeAnnotation::Str => 3,
                TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Float32 => {
                    TAG_FLOAT
                }
                TypeAnnotation::Decimal => TAG_DECIMAL,
                TypeAnnotation::Arr(_) => TAG_ARRAY,
                _ => TAG_INT,
            };
            out.push_str(&format!("  {} = lppo_rt_input({}, 0);\n", cname, tag));
            let vtag = match typ {
                TypeAnnotation::Str => TAG_STR,
                TypeAnnotation::Bool => TAG_BOOL,
                TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Float32 => {
                    TAG_FLOAT
                }
                TypeAnnotation::Decimal => TAG_DECIMAL,
                TypeAnnotation::Arr(_) => TAG_ARRAY,
                _ => TAG_INT,
            };
            if let TypeAnnotation::Arr(inner) = typ {
                if matches!(**inner, TypeAnnotation::Str) {
                    ctx.str_arrays.insert(var.clone(), true);
                }
            }
            ctx.var_tags.insert(var.clone(), vtag);
            Ok(())
        }

        Operation::Alloc { var, typ, location, size } => {
            let cname = ctx.ensure_local(var, out);
            let size_val = ctx.expr(size)?;
            match location {
                MemoryLocation::Stack => {
                    // Stack allocation: bind to addr_of(var_name) so that
                    // addr_of(var) + ptr_read/ptr_write operate on the same
                    // location, matching the interpreter's unified address space.
                    out.push_str(&format!(
                        "  {} = lppo_rt_addr_of((int64_t)(intptr_t)\"{}\");\n",
                        cname, var
                    ));
                    out.push_str(&format!("  lppo_rt_ptr_write({}, {});\n", cname, size_val));
                }
                MemoryLocation::Heap => {
                    // Heap allocation: allocate `size_val` slots (one per element),
                    // matching the interpreter's alloc semantics.
                    out.push_str(&format!("  {} = lppo_rt_alloc({});\n", cname, size_val));
                }
            }
            Ok(())
        }

        Operation::Dealloc(var) => {
            if let Some(cname) = ctx.locals.get(var).cloned() {
                out.push_str(&format!("  lppo_rt_dealloc({});\n", cname));
            }
            Ok(())
        }

        Operation::IndexedAssignment { target, index, value } => {
            let t = ctx.locals.get(target).cloned().unwrap_or_else(|| target.clone());
            let i = ctx.expr(index)?;
            let v = ctx.expr(value)?;
            let vt = expr_tag(value, &ctx.var_tags, &ctx.proc_return_types);
            out.push_str(&format!(
                "  {{ int64_t _t = {t}; lppo_arr_set(_t, {i}, {vt}, {v}); }}\n",
                t = t, i = i, vt = vt, v = v
            ));
            Ok(())
        }

        Operation::If {
            cond,
            then_ops,
            elifs,
            else_ops,
        } => {
            let cond_val = ctx.expr(cond)?;
            out.push_str(&format!("  if ({}) {{\n", cond_val));
            for op in then_ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("  }");
            for (econd, eops) in elifs {
                let ecv = ctx.expr(econd)?;
                out.push_str(&format!(" else if ({}) {{\n", ecv));
                for op in eops {
                    codegen_operation(op, ctx, out)?;
                }
                out.push_str("  }");
            }
            if let Some(eops) = else_ops {
                out.push_str(" else {\n");
                for op in eops {
                    codegen_operation(op, ctx, out)?;
                }
                out.push_str("  }");
            }
            out.push_str("\n");
            Ok(())
        }

        Operation::While { cond, ops, hints } => {
            for h in hints {
                match h {
                    LoopHint::Vectorize => {
                        out.push_str("  #pragma GCC ivdep\n");
                        out.push_str("  #pragma GCC simd\n");
                    },
                    LoopHint::Unroll(n) => out.push_str(&format!("  #pragma GCC unroll {n}\n")),
                }
            }
            let cond_val = ctx.expr(cond)?;
            out.push_str(&format!("  while ({}) {{\n", cond_val));
            for op in ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("  }\n");
            Ok(())
        }

        Operation::For { var, iterable, ops, hints } => {
            for h in hints {
                match h {
                    LoopHint::Vectorize => {
                        out.push_str("  #pragma GCC ivdep\n");
                        out.push_str("  #pragma GCC simd\n");
                    },
                    LoopHint::Unroll(n) => out.push_str(&format!("  #pragma GCC unroll {n}\n")),
                }
            }
            let arr = ctx.next_label("arr");
            let idx = ctx.next_label("idx");
            let len = ctx.next_label("len");
            let iter_val = ctx.expr(iterable)?;
            out.push_str("  {\n");
            out.push_str(&format!("    int64_t {arr} = {};\n", iter_val));
            out.push_str(&format!(
                "    int64_t {len} = lppo_rt_array_len({arr});\n",
                arr = arr,
                len = len
            ));
            out.push_str(&format!(
                "    for (int64_t {idx} = 0; {idx} < {len}; {idx}++) {{\n",
                idx = idx,
                len = len
            ));
            let elem_tag = iterable_elem_tag(iterable, ctx);
            let cname = ctx.ensure_local(var, out);
            out.push_str(&format!(
                "      {} = lppo_rt_array_get({}, {});\n",
                cname, arr, idx
            ));
            ctx.var_tags.insert(var.clone(), elem_tag);
            for op in ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("    }\n  }\n");
            Ok(())
        }

        Operation::Loop { ops, hints } => {
            for h in hints {
                match h {
                    LoopHint::Vectorize => {
                        out.push_str("  #pragma GCC ivdep\n");
                        out.push_str("  #pragma GCC simd\n");
                    },
                    LoopHint::Unroll(n) => out.push_str(&format!("  #pragma GCC unroll {n}\n")),
                }
            }
            out.push_str("  for (;;) {\n");
            for op in ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("  }\n");
            Ok(())
        }

        Operation::Break => {
            out.push_str("  break;\n");
            Ok(())
        }
        Operation::Continue => {
            out.push_str("  continue;\n");
            Ok(())
        }

        Operation::Scope { ops } | Operation::Unsafe { ops } | Operation::MemBlock { ops } => {
            out.push_str("  {\n");
            for op in ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("  }\n");
            Ok(())
        }

        Operation::Spawn { ops } => {
            // Fire-and-forget thread: run the block in a pthread with a snapshot
            // of the current locals.
            let mut snap_locals: Vec<String> = Vec::new();
            collect_locals(ops, &mut snap_locals);
            let mut seen: HashSet<String> = HashSet::new();
            snap_locals.retain(|l| seen.insert(l.clone()));
            let n = snap_locals.len();

            let helper_idx = ctx.next_label("spawn");
            let helper_name = format!("lppo_spawn_{}", helper_idx);

            let mut helper_code = String::new();
            helper_code.push_str(&format!(
                "static void {}(void* arg) {{\n",
                helper_name
            ));
            helper_code.push_str("    lppo_spawn_arg_t* a = (lppo_spawn_arg_t*)arg;\n");
            helper_code.push_str("    int64_t* env = a->env;\n");
            for (i, local) in snap_locals.iter().enumerate() {
                let cname = c_ident(local);
                helper_code.push_str(&format!("    int64_t {} = env[{}];\n", cname, i));
            }
            let mut snap_ctx = Ctx {
                locals: snap_locals
                    .iter()
                    .map(|l| (l.clone(), c_ident(l)))
                    .collect(),
                var_tags: HashMap::new(),
                label_counter: 0,
                string_indices: ctx.string_indices,
                proc_return_types: ctx.proc_return_types,
                procedures: ctx.procedures,
                return_type: ctx.return_type,
                str_arrays: HashMap::new(),
                closures: ctx.closures,
                closure_counter: ctx.closure_counter,
                parfor_helpers: ctx.parfor_helpers,
                spawn_helpers: ctx.spawn_helpers,
            };
            for op in ops {
                codegen_operation(op, &mut snap_ctx, &mut helper_code)?;
            }
            for (i, local) in snap_locals.iter().enumerate() {
                let cname = c_ident(local);
                helper_code.push_str(&format!("    env[{}] = {};\n", i, cname));
            }
            helper_code.push_str("}\n");
            ctx.parfor_helpers.push(helper_code);

            out.push_str("  {\n");
            out.push_str(&format!("    int64_t _spawn_env[{}] = {{", n));
            for (i, local) in snap_locals.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let cname = ctx
                    .locals
                    .get(local)
                    .cloned()
                    .unwrap_or_else(|| c_ident(local));
                out.push_str(&cname);
            }
            out.push_str("};\n");
            out.push_str(&format!(
                "    lppo_spawn_arg_t _spawn_arg = {{ .env = _spawn_env }};\n"
            ));
            out.push_str(&format!(
                "    pthread_t _spawn_thread;\n"
            ));
            out.push_str(&format!(
                "    pthread_create(&_spawn_thread, NULL, (void* (*)(void*)){}, &_spawn_arg);\n",
                helper_name
            ));
            // Detach (fire-and-forget)
            out.push_str(&format!("    pthread_detach(_spawn_thread);\n"));
            out.push_str("  }\n");
            Ok(())
        }
        Operation::ParallelFor { var, start, end, ops } => {
            let start_val = ctx.expr(start)?;
            let end_val = ctx.expr(end)?;

            // Shared locals: vars in body that also exist in the enclosing scope.
            let mut shared_locals: Vec<String> = Vec::new();
            collect_locals(ops, &mut shared_locals);
            shared_locals.retain(|l| ctx.locals.contains_key(l));
            let mut seen: HashSet<String> = HashSet::new();
            shared_locals.retain(|l| seen.insert(l.clone()));
            let n_shared = shared_locals.len();

            let loop_cname = c_ident(var);
            let helper_idx = ctx.next_label("parfor");
            let helper_name = format!("lppo_parfor_{}", helper_idx);

            let mut helper_code = String::new();
            helper_code.push_str(&format!(
                "static void {}(void* arg) {{\n",
                helper_name
            ));
            helper_code.push_str("    lppo_parfor_arg_t* a = (lppo_parfor_arg_t*)arg;\n");
            helper_code.push_str("    int64_t lo = a->start;\n");
            helper_code.push_str("    int64_t hi = a->end;\n");
            helper_code.push_str("    int64_t* env = a->env;\n");
            for (i, local) in shared_locals.iter().enumerate() {
                let cname = c_ident(local);
                helper_code.push_str(&format!("    int64_t {} = env[{}];\n", cname, i));
            }
            // Loop over the thread's index range.
            helper_code.push_str(&format!(
                "    for (int64_t {} = lo; {} < hi; {}++) {{\n",
                loop_cname, loop_cname, loop_cname
            ));
            let mut par_ctx = Ctx {
                locals: shared_locals
                    .iter()
                    .map(|l| (l.clone(), c_ident(l)))
                    .chain(std::iter::once((var.clone(), loop_cname.clone())))
                    .collect(),
                var_tags: HashMap::new(),
                label_counter: 0,
                string_indices: ctx.string_indices,
                proc_return_types: ctx.proc_return_types,
                procedures: ctx.procedures,
                return_type: ctx.return_type,
                str_arrays: HashMap::new(),
                closures: ctx.closures,
                closure_counter: ctx.closure_counter,
                parfor_helpers: ctx.parfor_helpers,
                spawn_helpers: ctx.spawn_helpers,
            };
            for op in ops {
                codegen_operation(op, &mut par_ctx, &mut helper_code)?;
            }
            helper_code.push_str("    }\n");
            for (i, local) in shared_locals.iter().enumerate() {
                let cname = c_ident(local);
                helper_code.push_str(&format!("    env[{}] = {};\n", i, cname));
            }
            helper_code.push_str("}\n");
            ctx.parfor_helpers.push(helper_code);

            const NT: i64 = 4;
            out.push_str("  {\n");
            out.push_str(&format!("    int64_t _pf_start = {};\n", start_val));
            out.push_str(&format!("    int64_t _pf_end = {};\n", end_val));
            out.push_str("    int64_t _pf_lo = _pf_start;\n");
            out.push_str("    int64_t _pf_hi = _pf_end;\n");
            out.push_str("    int64_t _pf_n = _pf_hi - _pf_lo;\n");
            out.push_str("    if (_pf_n > 0) {\n");
            out.push_str("    int _pf_nt = 4;\n");
            out.push_str("    int64_t _pf_chunk = (_pf_n + _pf_nt - 1) / _pf_nt;\n");

            // Per-thread env arrays
            out.push_str(&format!("    int64_t _pf_env[{}][{}];\n", NT, n_shared));
            for t in 0..4 {
                for (i, local) in shared_locals.iter().enumerate() {
                    let cname = ctx.locals.get(local).unwrap();
                    out.push_str(&format!(
                        "    _pf_env[{}][{}] = {};\n",
                        t, i, cname
                    ));
                }
            }

            // Thread args
            out.push_str(&format!("    lppo_parfor_arg_t _pf_args[{}];\n", NT));
            out.push_str(&format!("    pthread_t _pf_threads[{}];\n", NT));
            for t in 0..4 {
                let t_start = format!("_pf_lo + {} * _pf_chunk", t);
                let t_end = format!(
                    "(_pf_lo + {} * _pf_chunk < _pf_hi ? _pf_lo + {} * _pf_chunk : _pf_hi)",
                    t + 1, t + 1
                );
                out.push_str(&format!(
                    "    _pf_args[{}] = (lppo_parfor_arg_t) {{ {}, {}, _pf_env[{}] }};\n",
                    t, t_start, t_end, t
                ));
                out.push_str(&format!(
                    "    pthread_create(&_pf_threads[{}], NULL, (void* (*)(void*)){}, &_pf_args[{}]);\n",
                    t, helper_name, t
                ));
            }
            for t in 0..4 {
                out.push_str(&format!("    pthread_join(_pf_threads[{}], NULL);\n", t));
            }

            // Copy shared locals back from env[0]
            for (i, local) in shared_locals.iter().enumerate() {
                let cname = ctx.locals.get(local).unwrap();
                out.push_str(&format!("    {} = _pf_env[0][{}];\n", cname, i));
            }

            out.push_str("    }\n");
            out.push_str("  }\n");
            Ok(())
        }

        Operation::Pause {
            prompt,
            assign_to,
            is_async: _,
            ..
        } => {
            if let Some(p) = prompt {
                let pv = ctx.expr(p)?;
                out.push_str(&format!(
                    "  lppo_rt_print_value({}, {});\n",
                    TAG_STR, pv
                ));
                out.push_str("  lppo_rt_print_value(3, (int64_t)(intptr_t)\" \");\n");
                out.push_str("  lppo_rt_flush_stdout();\n");
            }
            let tmp = ctx.next_label("pause");
            out.push_str(&format!("  int64_t {} = lppo_rt_input(3, 0);\n", tmp));
            if let Some(name) = assign_to {
                let cname = ctx.ensure_local(name, out);
                out.push_str(&format!("  {} = {};\n", cname, tmp));
                ctx.var_tags.insert(name.clone(), TAG_STR);
            }
            Ok(())
        }
        Operation::Throw { message } => {
            let msg_val = ctx.expr(message)?;
            let msg_tag = expr_tag(message, &ctx.var_tags, &ctx.proc_return_types);
            out.push_str(&format!(
                "  {{ int64_t _exc_val = {}; int64_t _exc_tag = {}; const char* _exc_msg = (const char*)(intptr_t)lppo_rt_value_to_string(_exc_tag, _exc_val); lppo_exc_msg = (char*)_exc_msg; if (lppo_exc_sp > 0) {{ longjmp(lppo_exc_stack[lppo_exc_sp - 1], 1); }} else {{ fprintf(stderr, \"error: %s\\n\", _exc_msg); exit(1); }}; }};\n",
                msg_val, msg_tag
            ));
            Ok(())
        }
        Operation::Try {
            try_ops,
            catch_var,
            catch_ops,
            finally_ops,
        } => {
            let has_catch = catch_var.is_some() || !catch_ops.is_empty();
            out.push_str("  { int _had_exc = 0; lppo_exc_sp++; if (setjmp(lppo_exc_stack[lppo_exc_sp - 1]) == 0) {\n");
            for op in try_ops {
                codegen_operation(op, ctx, out)?;
            }
            out.push_str("    } else { _had_exc = 1; }\n");
            out.push_str("    lppo_exc_sp--;\n");
            if has_catch {
                out.push_str("    if (_had_exc) {\n");
                if let Some(var) = catch_var {
                    let cname = c_ident(&var);
                    ctx.locals.insert(var.clone(), cname.clone());
                    ctx.var_tags.insert(var.clone(), TAG_STR);
                    out.push_str(&format!("        int64_t {} = (int64_t)(intptr_t)lppo_rt_exc_msg();\n", cname));
                }
                for op in catch_ops {
                    codegen_operation(op, ctx, out)?;
                }
                out.push_str("    }\n");
            }
            // Finally always runs.
            for op in finally_ops {
                codegen_operation(op, ctx, out)?;
            }
            // Re-throw uncaught exceptions after finally.
            if !has_catch {
                out.push_str("    if (_had_exc) { lppo_rt_throw_impl(lppo_rt_exc_msg()); }\n");
            }
            out.push_str("  }\n");
            Ok(())
        }
    }
}

impl<'a> Ctx<'a> {
    /// Look up or create the C variable backing a LPPO name.
    fn ensure_local(&mut self, name: &str, out: &mut String) -> String {
        if let Some(c) = self.locals.get(name) {
            return c.clone();
        }
        let c = c_ident(name);
        self.locals.insert(name.to_string(), c.clone());
        out.push_str(&format!("  int64_t {} = 0;\n", c));
        c
    }
}

/// Emit a tagged print of `expr`, resolving aggregate element tags at runtime.
fn emit_print(ctx: &mut Ctx<'_>, expr: &Expr, out: &mut String) -> Result<(), String> {
    match expr {
        Expr::Index { target, index } => {
            let a = ctx.next_label("px");
            let t = ctx.expr(target)?;
            let i = ctx.expr(index)?;
            out.push_str(&format!(
                "  {{ int64_t {a} = {t}; int64_t {a}_i = lppo_norm_idx({i}, lppo_rt_array_len({a})); \
                 lppo_rt_print_value(lppo_rt_array_get_tag({a}, {a}_i), lppo_rt_array_get({a}, {a}_i)); }}\n",
                a = a,
                t = t,
                i = i
            ));
            Ok(())
        }
        Expr::FieldAccess { target, field } => {
            let a = ctx.next_label("pf");
            let t = ctx.expr(target)?;
            let lit = format!("(int64_t)(intptr_t)\"{}\"", crate::codegen_c::expr::escape_c(field));
            out.push_str(&format!(
                "  {{ int64_t {a} = {t}; lppo_rt_print_value(lppo_rt_struct_get_tag({a}, {lit}), lppo_rt_struct_get({a}, {lit})); }}\n",
                a = a,
                t = t,
                lit = lit
            ));
            Ok(())
        }
        Expr::Call { func, args } => {
            let raw = match func.as_ref() {
                Expr::Var(n) => n.clone(),
                Expr::QualifiedVar(qn) => crate::codegen_c::expr::qn_string(qn),
                _ => String::new(),
            };
            match (raw.as_str(), args.len()) {
                ("map_get", 2) => {
                    let a = ctx.next_label("pm");
                    let m = ctx.expr(&args[0])?;
                    let k = ctx.expr(&args[1])?;
                    let kt = expr_tag(&args[1], &ctx.var_tags, &ctx.proc_return_types);
                    out.push_str(&format!(
                        "  {{ int64_t {a} = {m}; int64_t {a}_k = {k}; \
                         lppo_rt_print_value(lppo_rt_map_get_tag({a}, {kt}, {a}_k), lppo_rt_map_get({a}, {kt}, {a}_k)); }}\n",
                        a = a,
                        m = m,
                        k = k,
                        kt = kt
                    ));
                    return Ok(());
                }
                ("tuple_get", 2) => {
                    let a = ctx.next_label("pt");
                    let t = ctx.expr(&args[0])?;
                    let i = ctx.expr(&args[1])?;
                    out.push_str(&format!(
                        "  {{ int64_t {a} = {t}; int64_t {a}_i = lppo_norm_idx({i}, 8); \
                         lppo_rt_print_value(lppo_rt_tuple_get_tag({a}, {a}_i), lppo_rt_tuple_get({a}, {a}_i)); }}\n",
                        a = a,
                        t = t,
                        i = i
                    ));
                    return Ok(());
                }
                ("enum_get", 2) => {
                    let a = ctx.next_label("pe");
                    let t = ctx.expr(&args[0])?;
                    let i = ctx.expr(&args[1])?;
                    out.push_str(&format!(
                        "  {{ int64_t {a} = {t}; int64_t {a}_i = {i}; \
                         lppo_rt_print_value(lppo_rt_enum_get_tag({a}, {a}_i), lppo_rt_enum_get({a}, {a}_i)); }}\n",
                        a = a,
                        t = t,
                        i = i
                    ));
                    return Ok(());
                }
                _ => {}
            }
            // For generic procedures with `TypeParam` return types, derive the
            // print tag from the argument that corresponds to the return type
            // parameter (positional match on the parameter list).
            let tag = match expr {
                Expr::Call { func, args } => {
                    if let Expr::Var(name) = func.as_ref() {
                        if let Some(return_type) = ctx.proc_return_types.get(name) {
                            if let TypeAnnotation::TypeParam(ret_param) = return_type {
                                if let Some(proc_body) = ctx.procedures.get(name) {
                                    if let Some(param_idx) = proc_body.params.iter().position(|(_, pt, _)| {
                                        matches!(pt, TypeAnnotation::TypeParam(pn) if pn == ret_param)
                                    }) {
                                        if let Some(arg) = args.get(param_idx) {
                                            return {
                                                let tag = expr_tag(arg, &ctx.var_tags, &ctx.proc_return_types);
                                                let val = ctx.expr(expr)?;
                                                out.push_str(&format!("  lppo_rt_print_value({}, {});\n", tag, val));
                                                Ok(())
                                            };
                                        }
                                    }
                                }
                            }
                        }
                    }
                    expr_tag(expr, &ctx.var_tags, &ctx.proc_return_types)
                }
                _ => expr_tag(expr, &ctx.var_tags, &ctx.proc_return_types),
            };
            let val = ctx.expr(expr)?;
            out.push_str(&format!("  lppo_rt_print_value({}, {});\n", tag, val));
            Ok(())
        }
        _ => {
            let tag = expr_tag(expr, &ctx.var_tags, &ctx.proc_return_types);
            let val = ctx.expr(expr)?;
            out.push_str(&format!("  lppo_rt_print_value({}, {});\n", tag, val));
            Ok(())
        }
    }
}

/// Element print tag for a `for` loop over this iterable.
fn iterable_elem_tag(expr: &Expr, ctx: &Ctx<'_>) -> i64 {
    if is_str_iterable(expr, ctx) {
        return TAG_STR;
    }
    match expr {
        Expr::Var(n) => match ctx.str_arrays.get(n) {
            Some(_) => TAG_INT,
            None => TAG_INT,
        },
        _ => TAG_INT,
    }
}

/// Is the iterable known to be an array of strings?
fn is_str_iterable(expr: &Expr, ctx: &Ctx<'_>) -> bool {
    match expr {
        Expr::Var(n) => ctx.str_arrays.get(n).copied().unwrap_or(false),
        other => is_str_array_expr(other, ctx),
    }
}

/// Is this expression a call that yields a string array?
fn is_str_array_expr(expr: &Expr, ctx: &Ctx<'_>) -> bool {
    match expr {
        Expr::Call { func, .. } => resolve_callee(func, ctx.proc_return_types)
            .map(|(n, _)| n == "lppo_rt_str_split" || n == "lppo_rt_map_keys")
            .unwrap_or(false),
        Expr::Var(n) => ctx.str_arrays.get(n).copied().unwrap_or(false),
        _ => false,
    }
}

/// Would printing this expression print an array of strings?
fn is_str_array_value(expr: &Expr, ctx: &Ctx<'_>) -> bool {
    is_str_array_expr(expr, ctx)
}

/// Infer the print tag a bound value will have at runtime.
fn infer_tag(expr: &Expr, ctx: &Ctx<'_>) -> i64 {
    match expr {
        Expr::Str(_) => TAG_STR,
        Expr::FString { .. } => TAG_STR,
        Expr::Array(_) => TAG_ARRAY,
        Expr::Bool(_) => TAG_BOOL,
        Expr::Char(_) => TAG_CHAR,
        Expr::Byte(_) => TAG_BYTE,
        Expr::Tuple(_) => TAG_DYN,
        Expr::EnumVariant { .. } => TAG_ENUM,
        Expr::StructInit { .. } => TAG_STRUCT,
        Expr::Float(_) => crate::codegen_c::TAG_FLOAT,
        Expr::Decimal(_) => crate::codegen_c::TAG_DECIMAL,
        Expr::Var(_) | Expr::QualifiedVar(_) | Expr::Index { .. } => expr_tag(expr, &ctx.var_tags, &ctx.proc_return_types),
        Expr::MethodCall { method, .. } => match method.as_str() {
            "push" | "iter" => TAG_ARRAY,
            _ => TAG_INT,
        },
        Expr::Call { func, .. } => {
            if let Ok((name, is_user)) = resolve_callee(func, ctx.proc_return_types) {
                if is_user {
                    return match name.as_str() {
                        n => match ctx
                            .proc_return_types
                            .iter()
                            .find(|(k, _)| crate::codegen_c::c_fn_name(k) == n)
                            .map(|(_, t)| t.clone())
                        {
                            Some(TypeAnnotation::Str) => TAG_STR,
                            Some(TypeAnnotation::Arr(_)) => TAG_ARRAY,
                            Some(TypeAnnotation::Bool) => TAG_BOOL,
                            Some(TypeAnnotation::Char) => TAG_CHAR,
                            Some(TypeAnnotation::Byte) => TAG_BYTE,
                            Some(TypeAnnotation::Tuple(_)) => TAG_DYN,
                            Some(TypeAnnotation::Map(..)) => TAG_MAP,
                            Some(TypeAnnotation::Set(_)) => TAG_SET,
                            Some(TypeAnnotation::Vector { .. }) => TAG_VECTOR,
                            Some(TypeAnnotation::Option(_) | TypeAnnotation::Result(..)) => TAG_ENUM,
                            Some(TypeAnnotation::Custom(_)) => TAG_DYN,
                            Some(TypeAnnotation::Float | TypeAnnotation::Float32
                                | TypeAnnotation::Float64) => crate::codegen_c::TAG_FLOAT,
                            Some(TypeAnnotation::Decimal) => crate::codegen_c::TAG_DECIMAL,
                            _ => TAG_INT,
                        },
                    };
                }
                return match name.as_str() {
                    "lppo_rt_json_parse" => TAG_JSON,
                    "lppo_rt_int_to_str" | "lppo_rt_str_concat" | "lppo_rt_str_upper"
                    | "lppo_rt_str_lower" | "lppo_rt_str_trim"
                    | "lppo_rt_strip_num" | "lppo_rt_strip_let" | "lppo_rt_strip_spec"
                    | "lppo_rt_str_replace" | "lppo_rt_str_slice" | "lppo_rt_str_repeat"
                    | "lppo_rt_str_pad_left" | "lppo_rt_str_pad_right"
                    | "lppo_rt_json_stringify" | "lppo_rt_system" | "lppo_rt_color"
                    | "lppo_rt_read_file" => TAG_STR,
                    "lppo_rt_tuple_make" => TAG_DYN,
                    "lppo_rt_map_new" | "lppo_rt_map_insert" | "lppo_rt_map_remove" => TAG_MAP,
                    "lppo_rt_set_new" | "lppo_rt_set_insert" | "lppo_rt_set_remove" => TAG_SET,
                    "lppo_rt_set_to_array" => TAG_ARRAY,
                    "lppo_rt_either" | "lppo_rt_array_make" | "lppo_rt_array_push" | "lppo_rt_str_split"
                    | "lppo_rt_map_keys" | "lppo_rt_simd_splat" | "lppo_rt_simd_add"
                    | "lppo_rt_simd_sub" | "lppo_rt_simd_mul" | "lppo_rt_simd_div"
                    | "lppo_rt_simd_insert" | "lppo_rt_simd_shuffle" => TAG_ARRAY,
                    "lppo_rt_vadd" | "lppo_rt_vmul" | "lppo_rt_vsub" | "lppo_rt_vdiv"
                    | "lppo_rt_vmin" | "lppo_rt_vmax" | "lppo_rt_vsqrt"
                    | "lppo_rt_vaddf" | "lppo_rt_vmulf" | "lppo_rt_vsubf" | "lppo_rt_vdivf"
                    | "lppo_rt_vminf" | "lppo_rt_vmaxf" | "lppo_rt_vsqrtf"
                    | "lppo_rt_vcmp" | "lppo_rt_vcmpf" | "lppo_rt_vselect"
                    | "vector" => TAG_VECTOR,
                    "lppo_rt_sqrt_f32" | "lppo_rt_sqrt_f64" | "lppo_rt_floor" | "lppo_rt_ceil"
                    | "lppo_rt_round" | "lppo_rt_sin" | "lppo_rt_cos" | "lppo_rt_fma"
                    | "lppo_rt_abs_f64" | "lppo_rt_min_f64" | "lppo_rt_max_f64"
                    | "lppo_rt_pow_f64" | "lppo_rt_int_to_f64"
                    | "lppo_rt_str_to_f64" => TAG_FLOAT,
                    "lppo_rt_f64_to_int" => TAG_INT,
                    "lppo_rt_write_file" | "lppo_rt_append_file" | "lppo_rt_file_exists"
                    | "lppo_rt_delete_file" | "lppo_rt_pool_free" => TAG_BOOL,
                    _ => TAG_INT,
                };
            }
            TAG_INT
        }
        Expr::Cast { expr, .. } => infer_tag(expr, ctx),
        Expr::Ref { target, .. } | Expr::Borrow { target, .. } => infer_tag(target, ctx),
        // Binary / unary arithmetic and calls whose result is a float must be
        // tagged TAG_FLOAT so the runtime renders them as doubles rather than
        // printing the raw integer bit pattern. Tag is derived from the
        // operand types (consulting var_tags for variables), not from the
        // expression shape alone.
        e if expr_tag(e, &ctx.var_tags, &ctx.proc_return_types) == crate::codegen_c::TAG_FLOAT => crate::codegen_c::TAG_FLOAT,
        e if expr_tag(e, &ctx.var_tags, &ctx.proc_return_types) == crate::codegen_c::TAG_DECIMAL => crate::codegen_c::TAG_DECIMAL,
        _ => TAG_INT,
    }
}
