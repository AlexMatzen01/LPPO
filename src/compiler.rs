use std::collections::{HashMap, HashSet};

use crate::ast::{
    AssignmentOp, BinaryOp, Expr, MatchArm, MatchArmBody, MemoryLocation, Pattern, Procedure,
    Program, QualifiedName, Statement, TypeAnnotation,
};
use crate::error::{LppoError, LppoResult};
use crate::runtime::{Operation, ProcedureBody, Value};

/// Converts an LPPO program into an executable representation.
pub fn compile_program(
    program: Program,
    strip: bool,
) -> LppoResult<HashMap<String, ProcedureBody>> {
    // Evaluate compile-time constants so they can be inlined into the generated
    // code. This is required by the C/AOT backend, which has no runtime
    // constant table (the interpreter resolves constants via CURRENT_CONSTANTS).
    let constants = crate::build_constants(&program, &HashMap::new(), program.ring0)?;

    let mut procedures = HashMap::new();

    // Compile module procedures with qualified names
    for module in program.modules {
        for proc in module.procedures {
            let qualified_name = format!("{}::{}", module.name, proc.name);
            if procedures.contains_key(&qualified_name) {
                return Err(LppoError::duplicate_procedure(qualified_name));
            }
            procedures.insert(qualified_name, compile_procedure(proc));
        }
    }

    // Compile top-level procedures
    for proc in program.procedures {
        // Skip header-only declarations (procedures without a body).
        if proc.statements.is_empty() {
            continue;
        }
        if procedures.contains_key(&proc.name) {
            return Err(LppoError::duplicate_procedure(proc.name));
        }
        procedures.insert(proc.name.clone(), compile_procedure(proc));
    }

    // Inline compile-time constants into every procedure's expression tree so
    // that `PI`, `MAX_BUFFER`, etc. become literal values in the C backend.
    for body in procedures.values_mut() {
        inline_constants_in_body(body, &constants);
    }

    // Dead-code elimination (only when strip is enabled): remove procedures
    // unreachable from `main`.
    if strip {
        let mut reachable: HashSet<String> = HashSet::new();
        if procedures.contains_key("main") {
            let mut worklist = vec!["main".to_string()];
            while let Some(name) = worklist.pop() {
                if !reachable.insert(name.clone()) {
                    continue;
                }
                if let Some(body) = procedures.get(&name) {
                    for op in &body.operations {
                        collect_called_procedures(op, &mut worklist);
                    }
                }
            }
        }
        procedures.retain(|name, _| reachable.contains(name));
    }

    Ok(procedures)
}

/// Collect procedure names called from a single `Operation`, descending into
/// nested operation sub-bodies.
fn collect_called_procedures(op: &Operation, worklist: &mut Vec<String>) {
    match op {
        Operation::Call(name, _) => {
            worklist.push(name.clone());
        }
        Operation::Emit(exprs) | Operation::Parallel(exprs) => {
            // Expressions don't directly call procedures (calls are Operations),
            // but nested operations within statements are handled separately.
            let _ = (exprs, worklist);
        }
        Operation::If { then_ops, elifs, else_ops, .. } => {
            for op in then_ops {
                collect_called_procedures(op, worklist);
            }
            for (_cond, ops) in elifs {
                for op in ops {
                    collect_called_procedures(op, worklist);
                }
            }
            if let Some(ops) = else_ops {
                for op in ops {
                    collect_called_procedures(op, worklist);
                }
            }
        }
        Operation::While { ops, .. } | Operation::Loop { ops, .. }
        | Operation::Scope { ops } | Operation::Unsafe { ops }
        | Operation::MemBlock { ops } | Operation::Spawn { ops } => {
            for op in ops {
                collect_called_procedures(op, worklist);
            }
        }
        Operation::For { ops, .. } => {
            for op in ops {
                collect_called_procedures(op, worklist);
            }
        }
        Operation::ParallelFor { ops, .. } => {
            for op in ops {
                collect_called_procedures(op, worklist);
            }
        }
        Operation::Try { try_ops, catch_ops, finally_ops, .. } => {
            for op in try_ops {
                collect_called_procedures(op, worklist);
            }
            for op in catch_ops {
                collect_called_procedures(op, worklist);
            }
            for op in finally_ops {
                collect_called_procedures(op, worklist);
            }
        }
        Operation::Return(Some(_)) | Operation::Return(None)
        | Operation::Throw { .. } | Operation::Pause { .. }
        | Operation::Alloc { .. } | Operation::Dealloc(_)
        | Operation::IndexedAssignment { .. } | Operation::CompoundAssignment { .. }
        | Operation::Let { .. } | Operation::Input { .. } | Operation::ExprStatement(_)
        | Operation::Break | Operation::Continue | Operation::Nop => {}
    }
}

/// Convert a runtime `Value` back into a literal `Expr` for inlining.
fn value_to_expr(v: &Value) -> Expr {
    match v {
        Value::Int(n) => Expr::Int(*n),
        Value::Float(f) => Expr::Float(f.to_string()),
        Value::Float32(f) => Expr::Float(f.to_string()),
        Value::Decimal(s) => Expr::Decimal(s.clone()),
        Value::Bool(b) => Expr::Bool(*b),
        Value::Str(s) => Expr::Str(s.clone()),
        Value::Char(c) => Expr::Char(*c),
        Value::Byte(b) => Expr::Byte(*b),
        _ => Expr::Int(0),
    }
}

/// Replace `Expr::Var` references to compile-time constants with their literal
/// `Expr` value, recursing into all sub-expressions.
fn inline_constants_in_expr(expr: &mut Expr, constants: &HashMap<String, Value>) {
    match expr {
        Expr::Var(name) => {
            if let Some(val) = constants.get(name) {
                *expr = value_to_expr(val);
            }
        }
        Expr::ConstRef(name) => {
            if let Some(val) = constants.get(name) {
                *expr = value_to_expr(val);
            }
        }
        Expr::Decimal(_) => {}
        Expr::BinaryOp { left, right, .. } => {
            inline_constants_in_expr(left, constants);
            inline_constants_in_expr(right, constants);
        }
        Expr::UnaryOp { operand, .. } => {
            inline_constants_in_expr(operand, constants);
        }
        Expr::Array(items) => {
            for item in items {
                inline_constants_in_expr(item, constants);
            }
        }
        Expr::Index { target, index } => {
            inline_constants_in_expr(target, constants);
            inline_constants_in_expr(index, constants);
        }
        Expr::MethodCall { target, args, .. } => {
            inline_constants_in_expr(target, constants);
            for arg in args {
                inline_constants_in_expr(arg, constants);
            }
        }
        Expr::FieldAccess { target, .. } => {
            inline_constants_in_expr(target, constants);
        }
        Expr::Ref { target, .. } => {
            inline_constants_in_expr(target, constants);
        }
        Expr::Deref(operand) => {
            inline_constants_in_expr(operand, constants);
        }
        Expr::MemRead(addr) => {
            inline_constants_in_expr(addr, constants);
        }
        Expr::MemWrite { addr, value } => {
            inline_constants_in_expr(addr, constants);
            inline_constants_in_expr(value, constants);
        }
        Expr::Cast { expr, .. } => {
            inline_constants_in_expr(expr, constants);
        }
        Expr::Borrow { target, .. } => {
            inline_constants_in_expr(target, constants);
        }
        Expr::Closure { body, .. } => {
            inline_constants_in_expr(body, constants);
        }
        Expr::Call { func, args } => {
            inline_constants_in_expr(func, constants);
            for arg in args {
                inline_constants_in_expr(arg, constants);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, value) in fields {
                inline_constants_in_expr(value, constants);
            }
        }
        Expr::Range { start, end, .. } => {
            inline_constants_in_expr(start, constants);
            inline_constants_in_expr(end, constants);
        }
        Expr::Vector(items) => {
            for item in items {
                inline_constants_in_expr(item, constants);
            }
        }
        Expr::MatchExpr { expr, arms } => {
            inline_constants_in_expr(expr, constants);
            for arm in arms.iter_mut() {
                inline_constants_in_pattern(&mut arm.pattern, constants);
                if let Some(guard) = &mut arm.guard {
                    inline_constants_in_expr(guard, constants);
                }
                match &mut arm.body {
                    crate::ast::MatchArmBody::Expr(e) => {
                        inline_constants_in_expr(e, constants);
                    }
                    crate::ast::MatchArmBody::Emit(exprs) => {
                        for e in exprs {
                            inline_constants_in_expr(e, constants);
                        }
                    }
                }
            }
        }
        Expr::Await(operand) | Expr::Async { body: operand } | Expr::Spawn { body: operand } | Expr::Join(operand) => {
            inline_constants_in_expr(operand, constants);
        }
        Expr::Handle { expr, handlers, .. } => {
            inline_constants_in_expr(expr, constants);
            for (_, body) in handlers {
                inline_constants_in_expr(body, constants);
            }
        }
        Expr::Tuple(items) => {
            for item in items {
                inline_constants_in_expr(item, constants);
            }
        }
        Expr::EnumVariant { args, .. } => {
            for arg in args {
                inline_constants_in_expr(arg, constants);
            }
        }
        Expr::Return(Some(operand)) => {
            inline_constants_in_expr(operand, constants);
        }
        Expr::FString { parts } => {
            for part in parts {
                if let crate::ast::FStringPart::Expr(e) = part {
                    inline_constants_in_expr(e, constants);
                }
            }
        }
        // Leaf literals and type-only nodes need no recursion:
        Expr::Int(_)
        | Expr::Float(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Char(_)
        | Expr::Byte(_)
        | Expr::SizeOf(_)
        | Expr::AlignOf(_)
        | Expr::QualifiedVar(_)
        | Expr::Return(None) => {}
    }
}

/// Replace constant references inside a match-arm pattern.
fn inline_constants_in_pattern(pattern: &mut crate::ast::Pattern, constants: &HashMap<String, Value>) {
    use crate::ast::Pattern;
    match pattern {
        Pattern::Literal(expr) => inline_constants_in_expr(expr, constants),
        Pattern::Tuple(items) => {
            for item in items {
                inline_constants_in_pattern(item, constants);
            }
        }
        Pattern::EnumVariant { fields, .. } => {
            for field in fields {
                inline_constants_in_pattern(field, constants);
            }
        }
        Pattern::Struct { fields, .. } => {
            for (_, field) in fields {
                inline_constants_in_pattern(field, constants);
            }
        }
        Pattern::Or(items) => {
            for item in items {
                inline_constants_in_pattern(item, constants);
            }
        }
        Pattern::Variable(_) | Pattern::Wildcard => {}
    }
}

/// Inline compile-time constants into every expression of a procedure body.
fn inline_constants_in_body(body: &mut ProcedureBody, constants: &HashMap<String, Value>) {
    inline_constants_in_ops(&mut body.operations, constants);
}

fn inline_constants_in_ops(ops: &mut Vec<Operation>, constants: &HashMap<String, Value>) {
    for op in ops {
        inline_constants_in_op(op, constants);
    }
}

fn inline_constants_in_op(op: &mut Operation, constants: &HashMap<String, Value>) {
    use crate::runtime::Operation::*;
    match op {
        Emit(exprs) | Parallel(exprs) => {
            for e in exprs {
                inline_constants_in_expr(e, constants);
            }
        }
        Input { prompt, .. } => {
            if let Some(p) = prompt {
                inline_constants_in_expr(p, constants);
            }
        }
        Alloc { size, .. } => {
            inline_constants_in_expr(size, constants);
        }
        IndexedAssignment { index, value, .. } => {
            inline_constants_in_expr(index, constants);
            inline_constants_in_expr(value, constants);
        }
        Call(_, args) => {
            for arg in args {
                inline_constants_in_expr(arg, constants);
            }
        }
        Let(_, expr) => {
            inline_constants_in_expr(expr, constants);
        }
        CompoundAssignment { value, .. } => {
            inline_constants_in_expr(value, constants);
        }
        If {
            cond,
            then_ops,
            elifs,
            else_ops,
        } => {
            inline_constants_in_expr(cond, constants);
            inline_constants_in_ops(then_ops, constants);
            for (cond, ops) in elifs {
                inline_constants_in_expr(cond, constants);
                inline_constants_in_ops(ops, constants);
            }
            if let Some(ops) = else_ops {
                inline_constants_in_ops(ops, constants);
            }
        }
        While { cond, ops, .. } => {
            inline_constants_in_expr(cond, constants);
            inline_constants_in_ops(ops, constants);
        }
        For { iterable, ops, .. } => {
            inline_constants_in_expr(iterable, constants);
            inline_constants_in_ops(ops, constants);
        }
        Loop { ops, .. } | Scope { ops } | Unsafe { ops } | MemBlock { ops } | Spawn { ops } => {
            inline_constants_in_ops(ops, constants);
        }
        Return(Some(expr)) => {
            inline_constants_in_expr(expr, constants);
        }
        Pause {
            prompt,
            timeout_ms,
            until,
            on_mismatch,
            on_timeout,
            ..
        } => {
            if let Some(p) = prompt {
                inline_constants_in_expr(p, constants);
            }
            if let Some(p) = timeout_ms {
                inline_constants_in_expr(p, constants);
            }
            if let Some(p) = until {
                inline_constants_in_expr(p, constants);
            }
            if let Some(p) = on_mismatch {
                inline_constants_in_expr(p, constants);
            }
            if let Some(p) = on_timeout {
                inline_constants_in_expr(p, constants);
            }
        }
        ExprStatement(expr) => {
            inline_constants_in_expr(expr, constants);
        }
        ParallelFor { start, end, ops, .. } => {
            inline_constants_in_expr(start, constants);
            inline_constants_in_expr(end, constants);
            inline_constants_in_ops(ops, constants);
        }
        Throw { message } => {
            inline_constants_in_expr(message, constants);
        }
        Try {
            try_ops,
            catch_ops,
            finally_ops,
            ..
        } => {
            inline_constants_in_ops(try_ops, constants);
            inline_constants_in_ops(catch_ops, constants);
            inline_constants_in_ops(finally_ops, constants);
        }
        Dealloc(_) | Break | Continue | Nop | Return(None) => {}
    }
}

fn compile_procedure(procedure: Procedure) -> ProcedureBody {
    let mut ctx = CompileCtx::new();
    let operations: Vec<Operation> = procedure
        .statements
        .into_iter()
        .map(|stmt| compile_statement(stmt, &mut ctx))
        .collect();
    // At end of procedure, deallocate any remaining heap-allocated variables
    let mut final_ops = operations;
    for var in ctx.current_heap_vars() {
        final_ops.push(Operation::Dealloc(var));
    }
    // Resolve generic type parameters: `Custom("T")` -> `TypeParam("T")` for
    // names declared in the procedure's generic parameter list, so the C
    // backend can tag parameters and return values correctly.
    let type_param_names: std::collections::HashSet<String> =
        procedure.generic_params.iter().cloned().collect();
    let resolve = |typ: TypeAnnotation| {
        match &typ {
            TypeAnnotation::Custom(name) if type_param_names.contains(name) => {
                TypeAnnotation::TypeParam(name.clone())
            }
            _ => typ,
        }
    };
    // Keep parameter names with their declared types: the native C backend
    // needs them to tag each parameter (e.g. Float64 vs Int64) so arithmetic
    // and printing use the correct representation. The optional default
    // expression is carried through so call sites can fill omitted arguments.
    let params: Vec<(String, TypeAnnotation, Option<Expr>)> = procedure
        .params
        .into_iter()
        .map(|p| (p.name, resolve(p.typ), p.default))
        .collect();
    ProcedureBody {
        params,
        operations: final_ops,
        return_type: Some(resolve(procedure.return_type)),
    }
}

fn qualified_name_to_string(qn: &QualifiedName) -> String {
    if qn.path.is_empty() {
        qn.name.clone()
    } else {
        format!("{}::{}", qn.path.join("::"), qn.name)
    }
}

/// Compilation context that tracks heap-allocated variables per scope level
/// for automatic deallocation at scope exit (no garbage collector needed).
struct CompileCtx {
    /// Stack of heap-allocated variable names per scope level
    heap_stack: Vec<HashSet<String>>,
    /// Counter for temporaries introduced by `match` lowering.
    match_counter: usize,
}

impl CompileCtx {
    fn new() -> Self {
        CompileCtx {
            heap_stack: vec![HashSet::new()],
            match_counter: 0,
        }
    }

    /// Enter a new scope level
    fn enter_scope(&mut self) {
        self.heap_stack.push(HashSet::new());
    }

    /// Exit the current scope level, returning heap variables to deallocate
    fn exit_scope(&mut self) -> Vec<String> {
        self.heap_stack.pop().unwrap_or_default().into_iter().collect()
    }

    /// Mark a variable as heap-allocated in the current scope
    fn mark_heap(&mut self, var: String) {
        self.heap_stack.last_mut().unwrap().insert(var);
    }

    /// Remove a variable from heap tracking (explicitly deallocated)
    fn unmark_heap(&mut self, var: &str) {
        if let Some(top) = self.heap_stack.last_mut() {
            top.remove(var);
        }
    }

    /// Get all heap-allocated variables in the current (top) scope
    fn current_heap_vars(&self) -> Vec<String> {
        self.heap_stack.last().cloned().unwrap_or_default().into_iter().collect()
    }
}

fn compile_statement(
    statement: Statement,
    ctx: &mut CompileCtx,
) -> Operation {
    match statement {
        Statement::Emit(exprs) => Operation::Emit(exprs),
        Statement::Parallel(branches) => Operation::Parallel(branches),
        Statement::Input { var, typ, prompt } => {
            // Type is compile-time only, runtime will parse based on context
            Operation::Input { var, typ, prompt }
        }
        Statement::Call(qualified_name, args) => {
            let name = qualified_name_to_string(&qualified_name);
            Operation::Call(name, args)
        }
        Statement::If {
            cond,
            then_branch,
            elifs,
            else_branch,
        } => {
            // compile nested statements into operations
            let mut then_ops = Vec::new();
            for stmt in then_branch {
                then_ops.push(compile_statement(stmt, ctx));
            }
            let elif_ops = elifs
                .into_iter()
                .map(|(c, stmts)| {
                    let mut ops = Vec::new();
                    for stmt in stmts {
                        ops.push(compile_statement(stmt, ctx));
                    }
                    (c, ops)
                })
                .collect();
            let else_ops = else_branch.map(|stmts| {
                let mut ops = Vec::new();
                for stmt in stmts {
                    ops.push(compile_statement(stmt, ctx));
                }
                ops
            });
            Operation::If {
                cond,
                then_ops,
                elifs: elif_ops,
                else_ops,
            }
        }
        Statement::While { cond, body, hints } => {
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::While { cond, ops, hints }
        }
        Statement::For {
            var,
            typ: _,
            iterable,
            body,
            hints,
        } => {
            // Type annotation is compile-time only, runtime doesn't track it
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::For { var, iterable, ops, hints }
        }
        Statement::Loop { body, hints } => {
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::Loop { ops, hints }
        }
        Statement::ConstDecl { .. } => {
            // Compile-time constant: no runtime operation
            Operation::Nop
        }
        Statement::Break => Operation::Break,
        Statement::Continue => Operation::Continue,
        Statement::Return(expr) => Operation::Return(expr),
        Statement::Let {
            name,
            typ,
            expr,
            is_mut: _,
            ownership: _,
        } => {
            // Type, mutability, and ownership are compile-time only.
            // When a `Vector`-typed variable is initialized with an array
            // literal, lower it to a `vector(...)` builtin call so the runtime
            // produces a `Value::Vector` (not a plain `Value::Array`).
            let expr = if matches!(typ.normalized(), TypeAnnotation::Vector { .. })
                && matches!(expr, Expr::Array(_))
            {
                if let Expr::Array(elements) = expr {
                    Expr::Call {
                        func: Box::new(Expr::Var("vector".to_string())),
                        args: elements,
                    }
                } else {
                    expr
                }
            } else {
                expr
            };
            // Type, mutability, and ownership are compile-time only
            // At runtime we just bind the value to the name
            Operation::Let(name, expr)
        }
        Statement::Alloc {
            var,
            typ,
            location,
            size,
        } => {
            // Track heap-allocated variables for automatic deallocation
            if matches!(location, MemoryLocation::Heap) {
                ctx.mark_heap(var.clone());
            }
            Operation::Alloc {
                var,
                typ,
                location,
                size,
            }
        }
        Statement::Dealloc(var) => {
            // Explicit deallocation: remove from heap tracking
            ctx.unmark_heap(&var);
            Operation::Dealloc(var)
        }
        Statement::Move { source, target } => {
            // Move is semantically like let target = source
            Operation::Let(target, Expr::Var(source))
        }
        Statement::Copy { source, target } => {
            // Copy is also like let target = source (values are copied)
            Operation::Let(target, Expr::Var(source))
        }
        Statement::Scope { name: _, body } => {
            // Enter a new scope, compile body, then insert Dealloc for heap vars
            ctx.enter_scope();
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            // Insert Dealloc operations for heap-allocated variables at scope exit
            for var in ctx.exit_scope() {
                ops.push(Operation::Dealloc(var));
            }
            Operation::Scope { ops }
        }
        Statement::Unsafe { body } => {
            // Unsafe blocks are treated as normal blocks at runtime
            // but bypass borrow checking at compile time
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::Unsafe { ops }
        }
        Statement::MemBlock { body } => {
            // Raw memory blocks are treated as normal blocks at runtime
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::MemBlock { ops }
        }
        Statement::Match { expr, arms } => compile_match(expr, arms, ctx),
        Statement::StructInit {
            name: _,
            typ: _,
            fields: _,
        } => {
            // Struct initialization - placeholder for now
            Operation::Nop
        }
        Statement::ExprStatement(Expr::MatchExpr { expr, arms }) => {
            compile_match(*expr, arms, ctx)
        }
        Statement::ExprStatement(expr) => {
            // Expression statement - evaluate expression for side effects
            Operation::ExprStatement(expr)
        }
        Statement::Assignment { target, op, value } => {
            match op {
                AssignmentOp::Assign => {
                    // Assignment: var = expr is similar to let var = expr but updates existing var
                    Operation::Let(target, value)
                }
                op => Operation::CompoundAssignment {
                    target,
                    op: op.clone(),
                    value,
                },
            }
        }
        Statement::IndexedAssignment {
            target,
            index,
            value,
        } => {
            // Indexed assignment: arr[i] = expr (clone-and-replace semantics).
            // The target must be a variable expression; non-variable targets
            // are rejected at runtime with a clear error.
            let target_name = match target.as_ref() {
                crate::ast::Expr::Var(name) => name.clone(),
                _ => String::new(),
            };
            Operation::IndexedAssignment {
                target: target_name,
                index: *index,
                value,
            }
        }
        Statement::Pause {
            prompt,
            timeout_ms,
            until,
            assign_to,
            on_mismatch,
            on_timeout,
            is_async,
        } => Operation::Pause {
            prompt,
            timeout_ms,
            until,
            assign_to,
            on_mismatch,
            on_timeout,
            is_async,
        },
        Statement::Spawn { body, is_async: _ } => {
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::Spawn { ops }
        }
        Statement::ParallelFor {
            var,
            start,
            end,
            body,
        } => {
            let mut ops = Vec::new();
            for stmt in body {
                ops.push(compile_statement(stmt, ctx));
            }
            Operation::ParallelFor {
                var: var.clone(),
                start: Box::new((*start).clone()),
                end: Box::new((*end).clone()),
                ops,
            }
        }
        Statement::Throw { message } => Operation::Throw { message },
        Statement::Try {
            try_block,
            catch,
            finally,
        } => {
            let mut try_ops = Vec::new();
            for stmt in try_block {
                try_ops.push(compile_statement(stmt, ctx));
            }
            let (catch_var, catch_ops) = match catch {
                Some(catch) => {
                    let mut ops = Vec::new();
                    for stmt in catch.body {
                        ops.push(compile_statement(stmt, ctx));
                    }
                    (catch.variable, ops)
                }
                None => (None, Vec::new()),
            };
            let mut finally_ops = Vec::new();
            for stmt in finally.unwrap_or_default() {
                finally_ops.push(compile_statement(stmt, ctx));
            }
            Operation::Try {
                try_ops,
                catch_var,
                catch_ops,
                finally_ops,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::TypeAnnotation;

    #[test]
    fn compiles_emit_and_parallel() {
        let program = Program {
            ring0: false,
            use_declarations: vec![],
            type_aliases: vec![],
            modules: vec![],
            procedures: vec![Procedure {
                name: "main".to_string(),
                params: vec![],
                return_type: TypeAnnotation::Void,
                lifetimes: vec![],
                generic_params: vec![],
                is_public: false,
                is_unsafe: false,
                statements: vec![
                    Statement::Emit(vec![Expr::Str("hello".into())]),
                    Statement::Parallel(vec![Expr::Str("one".into()), Expr::Str("two".into())]),
                ],
            }],
            structs: vec![],
            enums: vec![],
            traits: vec![],
            impls: vec![],
            const_decls: vec![],
        };
        let compiled = compile_program(program, false).expect("compile");
        assert!(compiled.contains_key("main"));
    }

    #[test]
    fn heap_alloc_is_deallocated_at_scope_exit() {
        let program = Program {
            ring0: false,
            use_declarations: vec![],
            type_aliases: vec![],
            modules: vec![],
            procedures: vec![Procedure {
                name: "main".to_string(),
                params: vec![],
                return_type: TypeAnnotation::Void,
                lifetimes: vec![],
                generic_params: vec![],
                is_public: false,
                is_unsafe: false,
                statements: vec![
                    Statement::Scope {
                        name: None,
                        body: vec![Statement::Alloc {
                            var: "buf".to_string(),
                            typ: TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
                            location: MemoryLocation::Heap,
                            size: Expr::Int(1024),
                        }],
                    },
                ],
            }],
            structs: vec![],
            enums: vec![],
            traits: vec![],
            impls: vec![],
            const_decls: vec![],
        };
        let compiled = compile_program(program, false).expect("compile");
        let main = compiled.get("main").unwrap();
        // Should have an Alloc followed by a Dealloc inside the scope
        let scope_ops: Vec<&Operation> = main
            .operations
            .iter()
            .flat_map(|op| match op {
                Operation::Scope { ops } => ops.iter().collect(),
                _ => Vec::new(),
            })
            .collect();
        assert!(scope_ops.iter().any(|op| matches!(op, Operation::Alloc { .. })));
        assert!(scope_ops.iter().any(|op| matches!(op, Operation::Dealloc(_))));
    }

    #[test]
    fn stack_alloc_is_not_deallocated() {
        let program = Program {
            ring0: false,
            use_declarations: vec![],
            type_aliases: vec![],
            modules: vec![],
            procedures: vec![Procedure {
                name: "main".to_string(),
                params: vec![],
                return_type: TypeAnnotation::Void,
                lifetimes: vec![],
                generic_params: vec![],
                is_public: false,
                is_unsafe: false,
                statements: vec![
                    Statement::Scope {
                        name: None,
                        body: vec![Statement::Alloc {
                            var: "x".to_string(),
                            typ: TypeAnnotation::Int64,
                            location: MemoryLocation::Stack,
                            size: Expr::Int(0),
                        }],
                    },
                ],
            }],
            structs: vec![],
            enums: vec![],
            traits: vec![],
            impls: vec![],
            const_decls: vec![],
        };
        let compiled = compile_program(program, false).expect("compile");
        let main = compiled.get("main").unwrap();
        // Stack alloc should NOT generate a Dealloc
        assert!(!main.operations.iter().any(|op| matches!(
            op,
            Operation::Dealloc(var) if var.as_str() == "x"
        )));
    }
}

// ---------------------------------------------------------------------------
// match lowering
// ---------------------------------------------------------------------------

fn builtin_call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Call {
        func: Box::new(Expr::Var(name.to_string())),
        args,
    }
}

fn and_expr(left: Option<Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(a), Some(b)) => Some(Expr::BinaryOp {
            left: Box::new(a),
            op: BinaryOp::And,
            right: Box::new(b),
        }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Compile `match expr { arms }` into a temp binding plus an if/elif chain.
fn compile_match(expr: Expr, arms: Vec<MatchArm>, ctx: &mut CompileCtx) -> Operation {
    ctx.match_counter += 1;
    let tmp = format!("__match{}", ctx.match_counter);

    let mut prologue = vec![Operation::Let(tmp.clone(), expr)];
    let mut branches: Vec<(Expr, Vec<Operation>)> = Vec::new();
    let mut fallback: Option<Vec<Operation>> = None;

    for arm in arms {
        let (cond, mut bindings) = pattern_test(&arm.pattern, &Expr::Var(tmp.clone()), ctx);
        let cond = match arm.guard {
            Some(guard) => and_expr(cond, Some(guard)),
            None => cond,
        };

        match arm.body {
            MatchArmBody::Emit(exprs) => bindings.push(Operation::Emit(exprs)),
            MatchArmBody::Expr(Expr::Return(value)) => {
                bindings.push(Operation::Return(value.map(|v| *v)))
            }
            MatchArmBody::Expr(e) => bindings.push(Operation::ExprStatement(e)),
        }

        match cond {
            Some(c) => branches.push((c, bindings)),
            None => {
                if fallback.is_none() {
                    fallback = Some(bindings);
                }
            }
        }
    }

    let inner = if branches.is_empty() {
        Operation::Scope {
            ops: fallback.unwrap_or_default(),
        }
    } else {
        let (first_cond, first_ops) = branches.remove(0);
        Operation::If {
            cond: first_cond,
            then_ops: first_ops,
            elifs: branches,
            else_ops: fallback,
        }
    };

    prologue.push(inner);
    Operation::Scope { ops: prologue }
}

/// Produce the condition and bindings for one pattern against `scrutinee`.
fn pattern_test(
    pattern: &Pattern,
    scrutinee: &Expr,
    ctx: &mut CompileCtx,
) -> (Option<Expr>, Vec<Operation>) {
    match pattern {
        Pattern::Wildcard => (None, Vec::new()),
        Pattern::Variable(name) => (None, vec![Operation::Let(name.clone(), scrutinee.clone())]),
        Pattern::Literal(lit) => (
            Some(Expr::BinaryOp {
                left: Box::new(scrutinee.clone()),
                op: BinaryOp::Eq,
                right: Box::new(lit.clone()),
            }),
            Vec::new(),
        ),
        Pattern::EnumVariant {
            variant, fields, ..
        } => {
            let cond = Expr::BinaryOp {
                left: Box::new(builtin_call(
                    "enum_tag",
                    vec![scrutinee.clone()],
                )),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Str(variant.clone())),
            };
            let (extra, mut ops) = sub_patterns(fields, scrutinee, "enum_get", ctx);
            (and_expr(Some(cond), extra), ops.drain(..).collect())
        }
        Pattern::Tuple(fields) => {
            let (cond, mut ops) = sub_patterns(fields, scrutinee, "tuple_get", ctx);
            (cond, ops.drain(..).collect())
        }
        Pattern::Struct { fields, .. } => {
            let mut cond: Option<Expr> = None;
            let mut ops = Vec::new();
            for (field, pat) in fields {
                let accessor = builtin_call(
                    "struct_field",
                    vec![scrutinee.clone(), Expr::Str(field.clone())],
                );
                let (c, mut b) = pattern_test(pat, &accessor, ctx);
                cond = and_expr(cond, c);
                ops.append(&mut b);
            }
            (cond, ops)
        }
        Pattern::Or(alts) => {
            let mut cond: Option<Expr> = None;
            let mut bindings: Vec<Operation> = Vec::new();
            for (i, alt) in alts.iter().enumerate() {
                let (c, mut b) = pattern_test(alt, scrutinee, ctx);
                if i == 0 {
                    bindings = b;
                }
                cond = match (cond, c) {
                    (Some(a), Some(b)) => Some(Expr::BinaryOp {
                        left: Box::new(a),
                        op: BinaryOp::Or,
                        right: Box::new(b),
                    }),
                    (Some(a), None) => Some(a),
                    (None, c) => c,
                };
            }
            (cond, bindings)
        }
    }
}

/// Destructure a tuple-like value (tuple/enum payload) into sub-patterns.
fn sub_patterns(
    fields: &[Pattern],
    scrutinee: &Expr,
    accessor: &str,
    ctx: &mut CompileCtx,
) -> (Option<Expr>, Vec<Operation>) {
    let mut cond: Option<Expr> = None;
    let mut ops = Vec::new();
    for (i, pat) in fields.iter().enumerate() {
        let accessor_expr = builtin_call(
            accessor,
            vec![scrutinee.clone(), Expr::Int(i as i64)],
        );
        let (c, mut b) = pattern_test(pat, &accessor_expr, ctx);
        cond = and_expr(cond, c);
        ops.append(&mut b);
    }
    (cond, ops)
}
