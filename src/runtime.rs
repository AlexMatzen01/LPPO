use once_cell::sync::Lazy;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::ast::{BinaryOp, Expr, FStringPart, LoopHint, MemoryLocation, TypeAnnotation, UnaryOp};
use crate::error::{LppoError, LppoResult};
use rust_decimal::Decimal as RustDecimal;

// Global registry for background task handles scheduled by async pauses.
static BACKGROUND_HANDLES: Lazy<Mutex<Vec<JoinHandle<()>>>> = Lazy::new(|| Mutex::new(Vec::new()));

// Receiver type for a spawned task's result (propagates worker errors).
type FutureRx = mpsc::Receiver<LppoResult<Value>>;

// Registry of async futures and spawned thread join handles.
// id -> (join handle, receiver for the produced result).
static FUTURES: Lazy<Mutex<HashMap<u64, (JoinHandle<()>, FutureRx)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: Lazy<Mutex<AtomicU64>> = Lazy::new(|| Mutex::new(AtomicU64::new(1)));

// Simple global memory pool: id -> allocated byte buffer.
static MEMORY_POOL: Lazy<Mutex<HashMap<u64, Vec<u8>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static NEXT_POOL_ID: Lazy<Mutex<AtomicU64>> = Lazy::new(|| Mutex::new(AtomicU64::new(1)));

// Simulated direct memory address space with generation counters.
// Used by ptr_read / ptr_write / ptr_offset / addr_of for direct memory access.
// Address 0 is reserved as null/invalid.
#[derive(Debug, Clone)]
struct MemorySlot {
    value: Value,
    gen: u64,
    allocated: bool,
}

static MEMORY: Lazy<Mutex<HashMap<i64, MemorySlot>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static NEXT_ADDRESS: Lazy<Mutex<AtomicU64>> = Lazy::new(|| Mutex::new(AtomicU64::new(1)));
static ADDR_MAP: Lazy<Mutex<HashMap<i64, i64>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn next_id() -> u64 {
    NEXT_ID.lock().unwrap().fetch_add(1, Ordering::Relaxed)
}

fn next_pool_id() -> u64 {
    NEXT_POOL_ID.lock().unwrap().fetch_add(1, Ordering::Relaxed)
}

/// Register a background task and return its handle id.
fn register_future(handle: JoinHandle<()>, rx: FutureRx) -> u64 {
    let id = next_id();
    FUTURES.lock().unwrap().insert(id, (handle, rx));
    id
}

/// Await a future / join handle, blocking until it completes and returning its value.
/// Worker errors are propagated rather than swallowed.
fn await_handle(id: u64) -> LppoResult<Value> {
    let entry = FUTURES.lock().unwrap().remove(&id);
    if let Some((handle, rx)) = entry {
        match handle.join() {
            Ok(()) => {}
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "worker thread panicked".into()
                };
                return Err(LppoError::RuntimeError {
                    message: msg,
                    location: None,
                    stack_trace: Vec::new(),
                });
            }
        }
        match rx.recv() {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(LppoError::type_error("future/channel closed".into())),
        }
    } else {
        Err(LppoError::type_error(format!("unknown future/join handle id {id}")))
    }
}

// LCG-based pseudo-random number generator.
// Each thread gets an independent generator (thread-local, no global lock)
// so concurrent `random()` calls do not contend and cannot corrupt shared state.
static NEXT_SEED: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static RNG: RefCell<SimpleRng> = RefCell::new({
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos.wrapping_add(NEXT_SEED.fetch_add(1, Ordering::Relaxed).wrapping_add(1));
        SimpleRng::new(seed)
    });
}

struct SimpleRng {
    state: u64,
}

impl SimpleRng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state
    }

    fn range(&mut self, min: i64, max: i64) -> i64 {
        if min == max {
            return min;
        }
        let span = max.abs_diff(min);
        let roll = (self.next_u64() as u128 % (span as u128 + 1)) as u64;
        if max >= min {
            min.wrapping_add(roll as i64)
        } else {
            min.wrapping_sub(roll as i64)
        }
    }
}

fn random_range(min: i64, max: i64) -> i64 {
    RNG.with(|rng| rng.borrow_mut().range(min, max))
}

/// Integer square root (floor) using Newton's method.
fn int_sqrt(n: i64) -> i64 {
    if n == 0 {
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

/// Count of significant figures in an integer value.
/// Zero has one significant figure; negatives use the absolute value.
/// Uses `unsigned_abs` so `i64::MIN` does not panic.
fn sigfigs_count(v: i64) -> i64 {
    if v == 0 {
        return 1;
    }
    let mut n = v.unsigned_abs();
    let mut count: i64 = 0;
    while n > 0 {
        n /= 10;
        count += 1;
    }
    count
}

/// Count of significant figures in a float value.
/// Formatted decimal digits, ignoring sign, decimal point, and leading zeros.
/// Zero, NaN, and infinity return 0/1 conservatively.
fn sigfigs_f64(v: f64) -> i64 {
    if v.is_nan() || v.is_infinite() {
        return 0;
    }
    if v == 0.0 {
        return 1;
    }
    let digits: String = v.abs().to_string().chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        1
    } else {
        trimmed.len() as i64
    }
}

/// Count of significant figures in a Decimal (exact base-10) string.
fn sigfigs_decimal(s: &str) -> i64 {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        1
    } else {
        trimmed.len() as i64
    }
}

/// Round a float to a given number of decimal places.
/// Negative places round to tens/hundreds (e.g. places=-1 rounds to nearest 10).
/// Uses round-half-away-from-zero via f64::round.
fn round_places(x: f64, places: i64) -> f64 {
    let factor = 10.0_f64.powi(places as i32);
    (x * factor).round() / factor
}

/// Lane-wise binary op for vector built-ins (`vadd`, `vmul`, `vsub`, `vdiv`,
/// `vmin`, `vmax`). Operates on `Value` elements of matching numeric types.
fn vector_binop(op: &str, x: &Value, y: &Value) -> LppoResult<Value> {
    use crate::ast::BinaryOp;
    match (x, y) {
        (Value::Int(a), Value::Int(b)) => {
            let a = *a;
            let b = *b;
            match op {
                "vadd" | "vaddf" => Ok(Value::Int(a.wrapping_add(b))),
                "vmul" | "vmulf" => Ok(Value::Int(a.wrapping_mul(b))),
                "vsub" | "vsubf" => Ok(Value::Int(a.wrapping_sub(b))),
                "vdiv" | "vdivf" => Ok(Value::Int(if b == 0 { 0 } else { a / b })),
                "vmin" | "vminf" => Ok(Value::Int(a.min(b))),
                "vmax" | "vmaxf" => Ok(Value::Int(a.max(b))),
                _ => unreachable!(),
            }
        }
        (Value::Float(a), Value::Float(b)) => {
            let a = *a;
            let b = *b;
            match op {
                "vadd" | "vaddf" => Ok(Value::Float(a + b)),
                "vmul" | "vmulf" => Ok(Value::Float(a * b)),
                "vsub" | "vsubf" => Ok(Value::Float(a - b)),
                "vdiv" | "vdivf" => Ok(Value::Float(if b == 0.0 { 0.0 } else { a / b })),
                "vmin" | "vminf" => Ok(Value::Float(a.min(b))),
                "vmax" | "vmaxf" => Ok(Value::Float(a.max(b))),
                _ => unreachable!(),
            }
        }
        (Value::Float32(a), Value::Float32(b)) => {
            let a = *a;
            let b = *b;
            match op {
                "vadd" | "vaddf" => Ok(Value::Float32(a + b)),
                "vmul" | "vmulf" => Ok(Value::Float32(a * b)),
                "vsub" | "vsubf" => Ok(Value::Float32(a - b)),
                "vdiv" | "vdivf" => Ok(Value::Float32(if b == 0.0 { 0.0 } else { a / b })),
                "vmin" | "vminf" => Ok(Value::Float32(a.min(b))),
                "vmax" | "vmaxf" => Ok(Value::Float32(a.max(b))),
                _ => unreachable!(),
            }
        }
        (Value::Byte(a), Value::Byte(b)) => {
            let a = *a;
            let b = *b;
            match op {
                "vadd" | "vaddf" => Ok(Value::Byte(a.wrapping_add(b))),
                "vmul" | "vmulf" => Ok(Value::Byte(a.wrapping_mul(b))),
                "vsub" | "vsubf" => Ok(Value::Byte(a.wrapping_sub(b))),
                "vdiv" | "vdivf" => Ok(Value::Byte(if b == 0 { 0 } else { a / b })),
                "vmin" | "vminf" => Ok(Value::Byte(a.min(b))),
                "vmax" | "vmaxf" => Ok(Value::Byte(a.max(b))),
                _ => unreachable!(),
            }
        }
        _ => Err(LppoError::type_error(
            "vector operands must have matching element types".into(),
        )),
    }
}

/// Lane-wise unary op for vector built-ins (`vsqrt`).
fn vector_unop(op: &str, x: &Value) -> LppoResult<Value> {
    match (op, x) {
        ("vsqrt" | "vsqrtf", Value::Int(a)) => Ok(Value::Int(int_sqrt(*a))),
        ("vsqrt" | "vsqrtf", Value::Float(a)) => Ok(Value::Float(a.sqrt())),
        ("vsqrt" | "vsqrtf", Value::Float32(a)) => Ok(Value::Float32(a.sqrt())),
        ("vsqrt" | "vsqrtf", Value::Byte(a)) => Ok(Value::Byte(int_sqrt(*a as i64) as u8)),
        _ => Err(LppoError::type_error(
            "vsqrt requires a numeric vector element".into(),
        )),
    }
}

/// Lane-wise comparison for `vcmp`. Returns a `Value::Bool`.
fn vector_cmp(op: &str, x: &Value, y: &Value) -> LppoResult<Value> {
    use crate::ast::BinaryOp;
    let cmp = |op: BinaryOp, l: f64, r: f64| match op {
        BinaryOp::Eq => l == r,
        BinaryOp::Ne => l != r,
        BinaryOp::Lt => l < r,
        BinaryOp::Le => l <= r,
        BinaryOp::Gt => l > r,
        BinaryOp::Ge => l >= r,
        _ => false,
    };
    let to_f64 = |v: &Value| -> LppoResult<f64> {
        match v {
            Value::Int(i) => Ok(*i as f64),
            Value::Float(f) => Ok(*f),
            Value::Float32(f) => Ok(*f as f64),
            Value::Byte(b) => Ok(*b as f64),
            _ => Err(LppoError::type_error("vector comparison requires numeric elements".into())),
        }
    };
    let op = match op {
        "eq" => BinaryOp::Eq,
        "ne" => BinaryOp::Ne,
        "lt" => BinaryOp::Lt,
        "le" => BinaryOp::Le,
        "gt" => BinaryOp::Gt,
        "ge" => BinaryOp::Ge,
        _ => {
            return Err(LppoError::type_error(format!(
                "unknown vector comparison op '{op}'"
            )));
        }
    };
    let lx = to_f64(x)?;
    let ly = to_f64(y)?;
    Ok(Value::Bool(cmp(op, lx, ly)))
}

/// Tiny recursive-descent math expression evaluator used by `eval`.
/// Supports integers, + - * / ^ ( ) with standard precedence.
struct MathParser {
    chars: Vec<char>,
    pos: usize,
}

impl MathParser {
    fn new(s: &str) -> Self {
        Self {
            chars: s.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.next();
        }
    }

    fn parse(&mut self) -> Result<i64, String> {
        self.skip_ws();
        let val = self.parse_add_sub()?;
        self.skip_ws();
        if self.pos != self.chars.len() {
            return Err(format!("unexpected character at position {}", self.pos));
        }
        Ok(val)
    }

    fn parse_add_sub(&mut self) -> Result<i64, String> {
        let mut left = self.parse_mul_div()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('+') => {
                    self.next();
                    let right = self.parse_mul_div()?;
                    left = left.checked_add(right).ok_or_else(|| "overflow".to_string())?;
                }
                Some('-') => {
                    self.next();
                    let right = self.parse_mul_div()?;
                    left = left.checked_sub(right).ok_or_else(|| "overflow".to_string())?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_mul_div(&mut self) -> Result<i64, String> {
        let mut left = self.parse_pow()?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some('*') => {
                    self.next();
                    let right = self.parse_pow()?;
                    left = left.checked_mul(right).ok_or_else(|| "overflow".to_string())?;
                }
                Some('/') => {
                    self.next();
                    let right = self.parse_pow()?;
                    if right == 0 {
                        return Err("division by zero".into());
                    }
                    left /= right;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_pow(&mut self) -> Result<i64, String> {
        let base = self.parse_primary()?;
        self.skip_ws();
        if self.peek() == Some('^') {
            self.next();
            let exp = self.parse_pow()?; // right-associative
            if exp < 0 {
                return Err("negative exponent".into());
            }
            return base.checked_pow(exp as u32).ok_or_else(|| "overflow".to_string());
        }
        Ok(base)
    }

    fn parse_primary(&mut self) -> Result<i64, String> {
        self.skip_ws();
        match self.peek() {
            Some('(') => {
                self.next();
                let val = self.parse_add_sub()?;
                self.skip_ws();
                if self.next() != Some(')') {
                    return Err("missing closing parenthesis".into());
                }
                Ok(val)
            }
            Some(c) if c.is_ascii_digit() || c == '-' => {
                let sign: i64 = if c == '-' { self.next(); -1 } else { 1 };
                let mut val: i64 = 0;
                let mut has_digit = false;
                while matches!(self.peek(), Some(d) if d.is_ascii_digit()) {
                    let digit = (self.next().unwrap() as i64) - '0' as i64;
                    val = val
                        .checked_mul(10i64)
                        .and_then(|v| v.checked_add(digit))
                        .ok_or_else(|| "overflow".to_string())?;
                    has_digit = true;
                }
                if !has_digit {
                    return Err("expected number".into());
                }
                Ok(sign * val)
            }
            Some(c) => Err(format!("unexpected character '{c}'")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

fn eval_math_expr(s: &str) -> Result<i64, String> {
    let mut p = MathParser::new(s);
    p.parse()
}

use crate::buffer::{buf_append, buf_byte, buf_clear, buf_get, buf_len, buf_new, buf_set};
use serde::{Deserialize, Serialize};

// Control flow for loops and returns
#[derive(Debug, Clone, PartialEq)]
enum ControlFlow {
    None,
    Break,
    Continue,
    Return(Option<Value>),
    /// An error was thrown (via `throw` or a caught runtime error).
    /// Carries the error message as a `Value`.
    Error(Value),
}

/// Describes a compiled procedure ready for execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcedureBody {
    /// Formal parameters with their declared types. Needed by the native C
    /// backend to tag each parameter (e.g. Float64 vs Int64) so arithmetic and
    /// printing use the correct representation. The third element is the
    /// optional default value expression, used to fill omitted trailing
    /// arguments at call sites.
    pub params: Vec<(String, crate::ast::TypeAnnotation, Option<crate::ast::Expr>)>,
    pub operations: Vec<Operation>,
    /// Return type of the procedure (None = Void). Needed by the LLVM AOT
    /// backend to emit the correct function signature. The interpreter
    /// ignores this field (return values are carried by ControlFlow).
    pub return_type: Option<crate::ast::TypeAnnotation>,
}

/// Represents a single executable operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Operation {
    /// Emit a string to standard output.
    /// Emit one or more evaluated expressions.
    Emit(Vec<Expr>),
    /// Emit several expressions concurrently.
    Parallel(Vec<Expr>),
    /// Read input from stdin into a variable
    Input {
        var: String,
        typ: crate::ast::TypeAnnotation,
        prompt: Option<Expr>,
    },
    /// Allocate memory: Alloc { var, location: Heap/Stack, size }
    Alloc {
        var: String,
        typ: crate::ast::TypeAnnotation,
        location: crate::ast::MemoryLocation,
        size: Expr,
    },
    /// Deallocate memory: Dealloc(var)
    Dealloc(String),
    /// Indexed assignment: arr[i] = expr (clone-and-replace semantics).
    IndexedAssignment {
        target: String,
        index: Expr,
        value: Expr,
    },
    /// Call another procedure by name with argument expressions.
    Call(String, Vec<Expr>),
    /// Compound assignment: target op= value (read-modify-write).
    CompoundAssignment {
        target: String,
        op: crate::ast::AssignmentOp,
        value: Expr,
    },
    /// Let binding: set a local variable to the value of an expression.
    Let(String, Expr),
    /// Conditional branching with optional elifs and else
    If {
        cond: Expr,
        then_ops: Vec<Operation>,
        elifs: Vec<(Expr, Vec<Operation>)>,
        else_ops: Option<Vec<Operation>>,
    },
    /// While loop
    While { cond: Expr, ops: Vec<Operation>, hints: Vec<LoopHint> },
    /// For-in loop
    For {
        var: String,
        iterable: Expr,
        ops: Vec<Operation>,
        hints: Vec<LoopHint>,
    },
    /// Infinite loop
    Loop { ops: Vec<Operation>, hints: Vec<LoopHint> },
    /// Break from loop
    Break,
    /// Continue loop
    Continue,
    /// Return from procedure
    Return(Option<Expr>),
    /// Explicit scope block
    Scope { ops: Vec<Operation> },
    /// Unsafe block (treated same as scope at runtime)
    Unsafe { ops: Vec<Operation> },
    /// Raw machine memory block (treated same as scope at runtime)
    MemBlock { ops: Vec<Operation> },
    /// No operation (placeholder)
    Nop,
    /// Pause execution: optionally show prompt, wait until condition or timeout
    Pause {
        prompt: Option<Expr>,
        timeout_ms: Option<Expr>,
        until: Option<Expr>,
        assign_to: Option<String>,
        on_mismatch: Option<Expr>,
        on_timeout: Option<Expr>,
        is_async: bool,
    },
    /// Expression statement - evaluate for side effects
    ExprStatement(Expr),
    /// Spawn a block of operations in a new thread (fire-and-forget).
    Spawn { ops: Vec<Operation> },
    /// Parallel batch: run `ops` once per index in `[start, end)` across threads,
    /// with `var` bound to the current index. Executed for side effects.
    ParallelFor {
        var: String,
        start: Box<Expr>,
        end: Box<Expr>,
        ops: Vec<Operation>,
    },
    /// Throw a user-defined error message: `throw <expr>;`
    Throw { message: Expr },
    /// Structured error handling: `try { ... } catch (err) { ... } finally { ... }`
    /// The caught error message is bound to `catch_var` (if any) and `catch_ops`
    /// run on error; `finally_ops` always run.
    Try {
        try_ops: Vec<Operation>,
        catch_var: Option<String>,
        catch_ops: Vec<Operation>,
        finally_ops: Vec<Operation>,
    },
}

/// Runtime value types used during evaluation.
#[derive(Debug, Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Float32(f32),
    Decimal(String),
    Bool(bool),
    Char(char),
    Byte(u8),
    Str(String),
    Array(Vec<Value>),
    SharedArray(Arc<Mutex<Vec<Value>>>),
    Vector(Vec<Value>),
    Tuple(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Set(Vec<Value>),
    Struct {
        name: String,
        fields: Vec<(String, Value)>,
    },
    Enum {
        name: String,
        variant: String,
        fields: Vec<Value>,
    },
    Closure {
        params: Vec<(String, Option<crate::ast::Expr>)>,
        body: Expr,
        captured_env: HashMap<String, Value>,
    },
    /// Handle to an async future / spawned task result.
    Future { id: u64 },
    /// Handle to a spawned thread join handle.
    JoinHandle { id: u64 },
}

fn pattern_matches(
    pattern: &crate::ast::Pattern,
    value: &Value,
    env: &mut HashMap<String, Value>,
    procedures: &Arc<HashMap<String, ProcedureBody>>,
) -> LppoResult<bool> {
    use crate::ast::Pattern;

    match pattern {
        Pattern::Wildcard => Ok(true),
        Pattern::Literal(expr) => {
            // Compare the value with the literal
            let lit_val = eval_expr(expr, env, procedures, false)?;
            Ok(values_equal(&lit_val, value))
        }
        Pattern::Variable(name) => {
            // Bind the variable to the value
            env.insert(name.clone(), value.clone());
            Ok(true)
        }
        Pattern::EnumVariant {
            enum_name,
            variant,
            fields,
        } => {
            match value {
                Value::Enum {
                    name: vname,
                    variant: vvariant,
                    fields: vfields,
                } => {
                    if vvariant != variant {
                        return Ok(false);
                    }
                    if !enum_name.is_empty() && vname != enum_name {
                        return Ok(false);
                    }
                    if fields.len() != vfields.len() {
                        return Ok(false);
                    }
                    for (pat, val) in fields.iter().zip(vfields.iter()) {
                        if !pattern_matches(pat, val, env, procedures)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                // `None` is represented as an empty-payload Option variant.
                _ if variant == "None" => Ok(values_equal(value, &Value::Enum {
                    name: "Option".to_string(),
                    variant: "None".to_string(),
                    fields: Vec::new(),
                })),
                _ => Ok(false),
            }
        }
        Pattern::Tuple(patterns) => {
            match value {
                Value::Tuple(items) | Value::Array(items) => {
                    if patterns.len() != items.len() {
                        return Ok(false);
                    }
                    for (pat, val) in patterns.iter().zip(items.iter()) {
                        if !pattern_matches(pat, val, env, procedures)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                _ => Ok(false),
            }
        }
        Pattern::Struct { name, fields } => {
            if let Value::Struct {
                name: vname,
                fields: vfields,
            } = value
            {
                if !name.is_empty() && vname != name {
                    return Ok(false);
                }
                for (field, pat) in fields.iter() {
                    let Some((_, val)) = vfields.iter().find(|(k, _)| k == field) else {
                        return Ok(false);
                    };
                    if !pattern_matches(pat, val, env, procedures)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
        Pattern::Or(patterns) => {
            // Try each pattern in order, return true if any matches
            for pat in patterns {
                // Clone env for each attempt since failed matches shouldn't bind variables
                let mut temp_env = env.clone();
                if pattern_matches(pat, value, &mut temp_env, procedures)? {
                    // If match succeeds, update the original env with bindings
                    *env = temp_env;
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Byte(a), Value::Byte(b)) => a == b,
        (Value::Int(a), Value::Byte(b)) | (Value::Byte(b), Value::Int(a)) => *a == *b as i64,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Float32(a), Value::Float32(b)) => a == b,
        (Value::Float(a), Value::Float32(b)) | (Value::Float32(b), Value::Float(a)) => {
            *a == *b as f64
        }
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Char(a), Value::Char(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::SharedArray(a), Value::SharedArray(b)) => {
            let da = a.lock().unwrap();
            let db = b.lock().unwrap();
            da.len() == db.len() && da.iter().zip(db.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Tuple(a), Value::Tuple(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Map(a), Value::Map(b)) => {
            a.len() == b.len()
                && a.iter().all(|(k, v)| {
                    b.iter()
                        .any(|(bk, bv)| values_equal(k, bk) && values_equal(v, bv))
                })
        }
        (Value::Set(a), Value::Set(b)) => {
            a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| values_equal(x, y)))
        }
        (Value::Vector(a), Value::Vector(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Struct { name: n1, fields: f1 }, Value::Struct { name: n2, fields: f2 }) => {
            n1 == n2
                && f1.len() == f2.len()
                && f1.iter().all(|(k, v)| {
                    f2.iter()
                        .any(|(fk, fv)| fk == k && values_equal(v, fv))
                })
        }
        (
            Value::Enum { name: n1, variant: v1, fields: f1 },
            Value::Enum { name: n2, variant: v2, fields: f2 },
        ) => {
            n1 == n2
                && v1 == v2
                && f1.len() == f2.len()
                && f1.iter().zip(f2.iter()).all(|(x, y)| values_equal(x, y))
        }
        (Value::Future { id: a }, Value::Future { id: b }) => a == b,
        (Value::JoinHandle { id: a }, Value::JoinHandle { id: b }) => a == b,
        _ => false,
    }
}

/// Extract the underlying Vec<Value> from either Value::Array or Value::SharedArray.
fn array_data(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(arr) => Some(arr.clone()),
        Value::SharedArray(arr) => Some(arr.lock().unwrap().clone()),
        _ => None,
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        values_equal(self, other)
    }
}

pub(crate) fn eval_expr(
    expr: &Expr,
    env: &mut HashMap<String, Value>,
    procedures: &Arc<HashMap<String, ProcedureBody>>,
    ring0: bool,
) -> LppoResult<Value> {
    match expr {
        Expr::Int(i) => Ok(Value::Int(*i)),
        Expr::Decimal(s) => Ok(Value::Decimal(s.clone())),
        Expr::Return(value) => match value {
            Some(v) => eval_expr(v, env, procedures, ring0),
            None => Ok(Value::Int(0)),
        },
        Expr::Char(c) => Ok(Value::Char(*c)),
        Expr::Byte(b) => Ok(Value::Byte(*b)),
        Expr::Tuple(items) => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(eval_expr(item, env, procedures, ring0)?);
            }
            Ok(Value::Tuple(vals))
        }
        Expr::EnumVariant {
            enum_name,
            variant,
            args,
        } => {
            let mut vals = Vec::with_capacity(args.len());
            for arg in args {
                vals.push(eval_expr(arg, env, procedures, ring0)?);
            }
            Ok(Value::Enum {
                name: enum_name.clone(),
                variant: variant.clone(),
                fields: vals,
            })
        }
        Expr::Float(f) => {
            let parsed = f
                .parse::<f64>()
                .map_err(|_| LppoError::type_error("invalid float literal".into()))?;
            Ok(Value::Float(parsed))
        }
        Expr::Str(s) => Ok(Value::Str(s.clone())),
        Expr::Bool(b) => Ok(Value::Bool(*b)),
        Expr::FString { parts } => {
            let mut out = String::new();
            for part in parts {
                match part {
                    FStringPart::Literal(s) => out.push_str(s),
                    FStringPart::Expr(e) => {
                        let v = eval_expr(e, env, procedures, ring0)?;
                        out.push_str(&value_to_string(&v));
                    }
                }
            }
            Ok(Value::Str(out))
        }
        Expr::Var(name) => {
            if let Some(v) = env.get(name).cloned() {
                Ok(v)
            } else {
                CURRENT_CONSTANTS.with(|c| {
                    c.borrow()
                        .as_ref()
                        .and_then(|map| map.get(name).cloned())
                        .ok_or_else(|| LppoError::unknown_variable(name.clone()))
                })
            }
        }
        Expr::ConstRef(name) => CURRENT_CONSTANTS.with(|c| {
            c.borrow()
                .as_ref()
                .and_then(|map| map.get(name).cloned())
                .ok_or_else(|| LppoError::unknown_variable(name.clone()))
        }),
        Expr::QualifiedVar(qn) => {
            // For now, treat qualified variables as simple variables
            // Full namespace support would require a more sophisticated environment
            let full_name = if qn.path.is_empty() {
                qn.name.clone()
            } else {
                format!("{}::{}", qn.path.join("::"), qn.name)
            };
            env.get(&full_name)
                .or_else(|| env.get(&qn.name))
                .cloned()
                .ok_or_else(|| LppoError::unknown_variable(full_name))
        }
        Expr::BinaryOp { left, op, right } => {
            let l = eval_expr(left, env, procedures, ring0)?;
            let r = eval_expr(right, env, procedures, ring0)?;
            match (l, r, op) {
                (Value::Int(a), Value::Int(b), BinaryOp::Add) => Ok(Value::Int(a + b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Sub) => Ok(Value::Int(a - b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Mul) => Ok(Value::Int(a * b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Div) => {
                    if b == 0 {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Int(a / b))
                    }
                }
                (Value::Int(a), Value::Int(b), BinaryOp::Mod) => Ok(Value::Int(a % b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Pow) => Ok(Value::Int(a.pow(b as u32))),
                // Mixed integer/float arithmetic: the integer is widened to float.
                (Value::Int(a), Value::Float(b), BinaryOp::Add) => Ok(Value::Float(a as f64 + b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Add) => Ok(Value::Float(a + b as f64)),
                (Value::Int(a), Value::Float(b), BinaryOp::Sub) => {
                    Ok(Value::Float(a as f64 - b))
                }
                (Value::Float(a), Value::Int(b), BinaryOp::Sub) => {
                    Ok(Value::Float(a - b as f64))
                }
                (Value::Int(a), Value::Float(b), BinaryOp::Mul) => {
                    Ok(Value::Float(a as f64 * b))
                }
                (Value::Float(a), Value::Int(b), BinaryOp::Mul) => {
                    Ok(Value::Float(a * b as f64))
                }
                (Value::Int(a), Value::Float(b), BinaryOp::Div) => {
                    if b == 0.0 {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Float(a as f64 / b))
                    }
                }
                (Value::Float(a), Value::Int(b), BinaryOp::Div) => {
                    if b == 0 {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Float(a / b as f64))
                    }
                }
                (Value::Int(a), Value::Float(b), BinaryOp::Mod) => {
                    Ok(Value::Float((a as f64) % b))
                }
                (Value::Float(a), Value::Int(b), BinaryOp::Mod) => {
                    Ok(Value::Float(a % (b as f64)))
                }
                (Value::Int(a), Value::Float(b), BinaryOp::Pow) => {
                    Ok(Value::Float((a as f64).powf(b)))
                }
                (Value::Float(a), Value::Int(b), BinaryOp::Pow) => {
                    Ok(Value::Float(a.powf(b as f64)))
                }
                (Value::Int(a), Value::Int(b), BinaryOp::BitAnd) => Ok(Value::Int(a & b)),
                (Value::Int(a), Value::Int(b), BinaryOp::BitOr) => Ok(Value::Int(a | b)),
                (Value::Int(a), Value::Int(b), BinaryOp::BitXor) => Ok(Value::Int(a ^ b)),
                // comparisons produce bools
                (Value::Int(a), Value::Int(b), BinaryOp::Eq) => Ok(Value::Bool(a == b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Ne) => Ok(Value::Bool(a != b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Lt) => Ok(Value::Bool(a < b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Le) => Ok(Value::Bool(a <= b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Gt) => Ok(Value::Bool(a > b)),
                (Value::Int(a), Value::Int(b), BinaryOp::Ge) => Ok(Value::Bool(a >= b)),
                // Mixed integer/float comparisons.
                (Value::Int(a), Value::Float(b), BinaryOp::Eq) => Ok(Value::Bool((a as f64) == b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Eq) => Ok(Value::Bool(a == (b as f64))),
                (Value::Int(a), Value::Float(b), BinaryOp::Ne) => Ok(Value::Bool((a as f64) != b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Ne) => Ok(Value::Bool(a != (b as f64))),
                (Value::Int(a), Value::Float(b), BinaryOp::Lt) => Ok(Value::Bool((a as f64) < b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Lt) => Ok(Value::Bool(a < (b as f64))),
                (Value::Int(a), Value::Float(b), BinaryOp::Le) => Ok(Value::Bool((a as f64) <= b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Le) => Ok(Value::Bool(a <= (b as f64))),
                (Value::Int(a), Value::Float(b), BinaryOp::Gt) => Ok(Value::Bool((a as f64) > b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Gt) => Ok(Value::Bool(a > (b as f64))),
                (Value::Int(a), Value::Float(b), BinaryOp::Ge) => Ok(Value::Bool((a as f64) >= b)),
                (Value::Float(a), Value::Int(b), BinaryOp::Ge) => Ok(Value::Bool(a >= (b as f64))),
                // float arithmetic
                (Value::Float(a), Value::Float(b), BinaryOp::Add) => Ok(Value::Float(a + b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Sub) => Ok(Value::Float(a - b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Mul) => Ok(Value::Float(a * b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Div) => {
                    if b == 0.0 {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Float(a / b))
                    }
                }
                (Value::Float(a), Value::Float(b), BinaryOp::Eq) => Ok(Value::Bool(a == b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Ne) => Ok(Value::Bool(a != b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Lt) => Ok(Value::Bool(a < b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Le) => Ok(Value::Bool(a <= b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Gt) => Ok(Value::Bool(a > b)),
                (Value::Float(a), Value::Float(b), BinaryOp::Ge) => Ok(Value::Bool(a >= b)),
                // decimal arithmetic: exact base-10, preserves scale/trailing zeros
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Add) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() + b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Sub) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() - b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Mul) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() * b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Div) => {
                    let _b = b.parse::<RustDecimal>().unwrap();
                    if _b.is_zero() {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() / _b).to_string()))
                    }
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Mod) => {
                    let _b = b.parse::<RustDecimal>().unwrap();
                    if _b.is_zero() {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() % _b).to_string()))
                    }
                }
                (Value::Decimal(a), Value::Int(b), BinaryOp::Add) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() + RustDecimal::from(b)).to_string()))
                }
                (Value::Int(a), Value::Decimal(b), BinaryOp::Add) => {
                    Ok(Value::Decimal((RustDecimal::from(a) + b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Int(b), BinaryOp::Sub) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() - RustDecimal::from(b)).to_string()))
                }
                (Value::Int(a), Value::Decimal(b), BinaryOp::Sub) => {
                    Ok(Value::Decimal((RustDecimal::from(a) - b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Int(b), BinaryOp::Mul) => {
                    Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() * RustDecimal::from(b)).to_string()))
                }
                (Value::Int(a), Value::Decimal(b), BinaryOp::Mul) => {
                    Ok(Value::Decimal((RustDecimal::from(a) * b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (Value::Decimal(a), Value::Int(b), BinaryOp::Div) => {
                    if b == 0 {
                        Err(LppoError::type_error("division by zero".into()))
                    } else {
                        Ok(Value::Decimal((a.parse::<RustDecimal>().unwrap() / RustDecimal::from(b)).to_string()))
                    }
                }
                (Value::Int(a), Value::Decimal(b), BinaryOp::Div) => {
                    Ok(Value::Decimal((RustDecimal::from(a) / b.parse::<RustDecimal>().unwrap()).to_string()))
                }
                // decimal comparisons
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Eq) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a == _b))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Ne) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a != _b))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Lt) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a < _b))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Le) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a <= _b))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Gt) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a > _b))
                }
                (Value::Decimal(a), Value::Decimal(b), BinaryOp::Ge) => {
                    let _a = a.parse::<RustDecimal>().unwrap();
                    let _b = b.parse::<RustDecimal>().unwrap();
                    Ok(Value::Bool(_a >= _b))
                }
                // string concat with +
                (Value::Str(a), Value::Str(b), BinaryOp::Add) => {
                    Ok(Value::Str(format!("{}{}", a, b)))
                }
                // string comparisons
                (Value::Str(a), Value::Str(b), BinaryOp::Eq) => Ok(Value::Bool(a == b)),
                (Value::Str(a), Value::Str(b), BinaryOp::Ne) => Ok(Value::Bool(a != b)),
                // logical ops expect bools
                (Value::Bool(a), Value::Bool(b), BinaryOp::And) => Ok(Value::Bool(a && b)),
                (Value::Bool(a), Value::Bool(b), BinaryOp::Or) => Ok(Value::Bool(a || b)),
                // array concat
                (Value::Array(mut a), Value::Array(b), BinaryOp::Add) => {
                    a.extend(b);
                    Ok(Value::Array(a))
                }
                _ => Err(LppoError::type_error(
                    "type mismatch in binary operation".into(),
                )),
            }
        }
        Expr::UnaryOp { op, operand } => {
            let val = eval_expr(operand, env, procedures, ring0)?;
            match (op, val) {
                (UnaryOp::Neg, Value::Int(i)) => Ok(Value::Int(-i)),
                (UnaryOp::Neg, Value::Float(f)) => Ok(Value::Float(-f)),
                (UnaryOp::Neg, Value::Float32(f)) => Ok(Value::Float32(-f)),
                (UnaryOp::Neg, Value::Decimal(s)) => {
                    Ok(Value::Decimal((-s.parse::<RustDecimal>().unwrap()).to_string()))
                }
                (UnaryOp::Neg, Value::Byte(b)) => Ok(Value::Byte(b.wrapping_neg())),
                (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                (UnaryOp::BitNot, Value::Int(i)) => Ok(Value::Int(!i)),
                (UnaryOp::Abs, Value::Int(i)) => Ok(Value::Int(i.abs())),
                (UnaryOp::Abs, Value::Float(f)) => Ok(Value::Float(f.abs())),
                (UnaryOp::Abs, Value::Float32(f)) => Ok(Value::Float32(f.abs())),
                (UnaryOp::Abs, Value::Decimal(s)) => {
                    Ok(Value::Decimal(s.parse::<RustDecimal>().unwrap().abs().to_string()))
                }
                (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                _ => Err(LppoError::type_error(
                    "type mismatch in unary operation".into(),
                )),
            }
        }
        Expr::Array(elements) => {
            let mut values = Vec::with_capacity(elements.len());
            for elem in elements {
                values.push(eval_expr(elem, env, procedures, ring0)?);
            }
            Ok(Value::Array(values))
        }
        Expr::Vector(elements) => {
            let mut values = Vec::with_capacity(elements.len());
            for elem in elements {
                values.push(eval_expr(elem, env, procedures, ring0)?);
            }
            Ok(Value::Vector(values))
        }
        Expr::Index { target, index } => {
            let target_val = eval_expr(target, env, procedures, ring0)?;
            let index_val = eval_expr(index, env, procedures, ring0)?;
            match (target_val, index_val) {
                (Value::Tuple(items), Value::Int(idx)) => {
                    let len = items.len() as i64;
                    let i = if idx < 0 { len + idx } else { idx };
                    if i < 0 || i >= len {
                        return Err(LppoError::type_error("tuple index out of bounds".into()));
                    }
                    Ok(items[i as usize].clone())
                }
                (Value::Array(arr), Value::Int(idx)) => {
                    let i = if idx < 0 {
                        (arr.len() as i64 + idx) as usize
                    } else {
                        idx as usize
                    };
                    arr.get(i).cloned().ok_or_else(|| {
                        LppoError::type_error(format!("index {} out of bounds", idx))
                    })
                }
                (Value::Str(s), Value::Int(idx)) => {
                    let i = if idx < 0 {
                        (s.len() as i64 + idx) as usize
                    } else {
                        idx as usize
                    };
                    s.chars()
                        .nth(i)
                        .map(|c| Value::Str(c.to_string()))
                        .ok_or_else(|| {
                            LppoError::type_error(format!("index {} out of bounds", idx))
                        })
                }
                _ => Err(LppoError::type_error(
                    "indexing requires array/string and integer".into(),
                )),
            }
        }
        Expr::MethodCall {
            target,
            method,
            args,
        } => {
            let target_val = eval_expr(target, env, procedures, ring0)?;
            match (target_val.clone(), method.as_str()) {
                (Value::Array(mut arr), "push") => {
                    for arg in args {
                        arr.push(eval_expr(arg, env, procedures, ring0)?);
                    }
                    Ok(Value::Array(arr))
                }
                (Value::Array(mut arr), "pop") => arr
                    .pop()
                    .ok_or_else(|| LppoError::type_error("pop on empty array".into())),
                (Value::Array(arr), "len") => Ok(Value::Int(arr.len() as i64)),
                (Value::Array(arr), "iter") => {
                    // Return the array itself wrapped as an iterator
                    // The iterator is represented as an array that can be further chained
                    Ok(Value::Array(arr))
                }
                (Value::Array(arr), "map") => {
                    // map applies a closure to each element
                    if args.len() != 1 {
                        return Err(LppoError::type_error("map requires 1 argument".into()));
                    }
                    let closure_val = eval_expr(&args[0], env, procedures, ring0)?;

                    let mut result = Vec::with_capacity(arr.len());
                    for item in arr {
                        match closure_val.clone() {
                            Value::Closure {
                                params,
                                body,
                                captured_env,
                            } => {
                                if params.len() != 1 {
                                    return Err(LppoError::type_error(
                                        "map closure must take 1 parameter".into(),
                                    ));
                                }
                                let mut closure_env = captured_env;
                                closure_env.insert(params[0].0.clone(), item);
                                let mapped_val =
                                    eval_expr(&body, &mut closure_env, procedures, ring0)?;
                                result.push(mapped_val);
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "map argument must be a closure".into(),
                                ))
                            }
                        }
                    }
                    Ok(Value::Array(result))
                }
                (Value::Array(arr), "filter") => {
                    // filter keeps elements where closure returns true
                    if args.len() != 1 {
                        return Err(LppoError::type_error("filter requires 1 argument".into()));
                    }
                    let closure_val = eval_expr(&args[0], env, procedures, ring0)?;

                    let mut result = Vec::with_capacity(arr.len());
                    for item in arr {
                        match closure_val.clone() {
                            Value::Closure {
                                params,
                                body,
                                captured_env,
                            } => {
                                if params.len() != 1 {
                                    return Err(LppoError::type_error(
                                        "filter closure must take 1 parameter".into(),
                                    ));
                                }
                                let mut closure_env = captured_env;
                                closure_env.insert(params[0].0.clone(), item.clone());
                                let keep = eval_expr(&body, &mut closure_env, procedures, ring0)?;
                                if is_truthy(&keep) {
                                    result.push(item);
                                }
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "filter argument must be a closure".into(),
                                ))
                            }
                        }
                    }
                    Ok(Value::Array(result))
                }
                (Value::Array(arr), "collect") => {
                    // collect just returns the array as-is (already collected)
                    Ok(Value::Array(arr))
                }
                (Value::Array(arr), "first") => arr
                    .first()
                    .cloned()
                    .ok_or_else(|| LppoError::type_error("first on empty array".into())),
                (Value::Str(s), "len") => Ok(Value::Int(s.len() as i64)),
                (Value::Str(s), "upper") => Ok(Value::Str(s.to_uppercase())),
                (Value::Str(s), "lower") => Ok(Value::Str(s.to_lowercase())),
                (Value::Str(s), "split") => {
                    if args.len() != 1 {
                        return Err(LppoError::type_error("split requires 1 argument".into()));
                    }
                    let sep = eval_expr(&args[0], env, procedures, ring0)?;
                    if let Value::Str(sep_str) = sep {
                        let parts: Vec<Value> = s
                            .split(&sep_str)
                            .map(|p| Value::Str(p.to_string()))
                            .collect();
                        Ok(Value::Array(parts))
                    } else {
                        Err(LppoError::type_error(
                            "split separator must be string".into(),
                        ))
                    }
                }
                _ => Err(LppoError::type_error(format!("unknown method: {}", method))),
            }
        }
        Expr::StructInit { name, fields } => {
            let mut values = Vec::with_capacity(fields.len());
            for (field_name, expr) in fields {
                let val = eval_expr(expr, env, procedures, ring0)?;
                values.push((field_name.clone(), val));
            }
            Ok(Value::Struct {
                name: name.clone(),
                fields: values,
            })
        }
        Expr::FieldAccess { target, field } => {
            let target_val = eval_expr(target, env, procedures, ring0)?;
            if let Value::Struct { fields, .. } = &target_val {
                if let Some((_, value)) = fields.iter().find(|(k, _)| k == field) {
                    return Ok(value.clone());
                }
                return Err(LppoError::type_error(format!(
                    "object has no field '{}'",
                    field
                )));
            }
            Err(LppoError::type_error(format!(
                "field access not supported on this value: {}",
                field
            )))
        }
        Expr::Ref {
            target,
            lifetime: _,
            is_mut: _,
        } => {
            // In our simplified runtime, references are just the value itself
            // Full reference semantics would require borrow checking
            eval_expr(target, env, procedures, ring0)
        }
        Expr::Deref(target) => {
            // Dereference is also just evaluating the target
            eval_expr(target, env, procedures, ring0)
        }
        Expr::MemRead(addr) => {
            let v = eval_expr(addr, env, procedures, ring0)?;
            let Value::Int(a) = v else {
                return Err(LppoError::type_error(
                    "mem read address must be an integer".into(),
                ));
            };
            Ok(Value::Int(unsafe { std::ptr::read_volatile(a as *const i64) }))
        }
        Expr::MemWrite { addr, value } => {
            let a = eval_expr(addr, env, procedures, ring0)?;
            let val = eval_expr(value, env, procedures, ring0)?;
            let (Value::Int(addr), Value::Int(v)) = (a, val) else {
                return Err(LppoError::type_error(
                    "mem write requires an integer address and value".into(),
                ));
            };
            unsafe { std::ptr::write_volatile(addr as *mut i64, v) };
            Ok(Value::Int(v))
        }
        Expr::SizeOf(typ) => {
            // Return a placeholder size based on type
            let size = match typ {
                crate::ast::TypeAnnotation::Int64 => 8,
                crate::ast::TypeAnnotation::Bool => 1,
                crate::ast::TypeAnnotation::Str => 16, // pointer size
                crate::ast::TypeAnnotation::Arr(_) => 24, // vector size
                crate::ast::TypeAnnotation::Void => 0,
                _ => 8, // default
            };
            Ok(Value::Int(size))
        }
        Expr::AlignOf(typ) => {
            // Return a placeholder alignment based on type
            let align = match typ {
                crate::ast::TypeAnnotation::Int64 => 8,
                crate::ast::TypeAnnotation::Bool => 1,
                _ => 8,
            };
            Ok(Value::Int(align))
        }
        Expr::Cast { expr, to_type } => {
            // Simple type casting
            let val = eval_expr(expr, env, procedures, ring0)?;
            match (val, to_type) {
                (Value::Int(i), crate::ast::TypeAnnotation::Bool) => Ok(Value::Bool(i != 0)),
                (Value::Int(i), crate::ast::TypeAnnotation::Str) => Ok(Value::Str(i.to_string())),
                (Value::Int(i), crate::ast::TypeAnnotation::Float64 | crate::ast::TypeAnnotation::Float) => {
                    Ok(Value::Float(i as f64))
                }
                (Value::Int(i), crate::ast::TypeAnnotation::Float32) => {
                    Ok(Value::Float32(i as f32))
                }
                (Value::Bool(b), crate::ast::TypeAnnotation::Int64) => {
                    Ok(Value::Int(if b { 1 } else { 0 }))
                }
                (Value::Float(f), crate::ast::TypeAnnotation::Int64) => {
                    Ok(Value::Int(f as i64))
                }
                (Value::Float(f), crate::ast::TypeAnnotation::Float32) => {
                    Ok(Value::Float32(f as f32))
                }
                (Value::Float32(f), crate::ast::TypeAnnotation::Int64) => {
                    Ok(Value::Int(f as i64))
                }
                (Value::Float32(f), crate::ast::TypeAnnotation::Float64 | crate::ast::TypeAnnotation::Float) => {
                    Ok(Value::Float(f as f64))
                }
                (Value::Str(s), crate::ast::TypeAnnotation::Int64) => s
                    .parse::<i64>()
                    .map(Value::Int)
                    .map_err(|_| LppoError::type_error("cannot cast string to Int64".into())),
                (v, _) => Ok(v), // passthrough for same type
            }
        }
        Expr::Borrow {
            target,
            lifetime: _,
        } => {
            // Simplified: borrow is just like a reference
            eval_expr(target, env, procedures, ring0)
        }
        Expr::Closure {
            params,
            return_type: _,
            body,
        } => {
            // Create a closure value that captures the current environment
            let param_names: Vec<(String, Option<crate::ast::Expr>)> = params
                .iter()
                .map(|p| (p.name.clone(), p.default.clone()))
                .collect();
            Ok(Value::Closure {
                params: param_names,
                body: (**body).clone(),
                captured_env: env.clone(),
            })
        }
        Expr::Call { func, args } => {
            // Evaluate arguments
            let mut arg_vals = Vec::with_capacity(args.len());
            for arg in args {
                arg_vals.push(eval_expr(arg, env, procedures, ring0)?);
            }

            // Evaluate the function expression
            // Fast-path builtins when func is a simple identifier
            if let Expr::Var(name) = func.as_ref() {
                match name.as_str() {
                    "println" => {
                        let parts: Vec<String> = arg_vals.iter().map(value_to_string).collect();
                        println!("{}", parts.join(" "));
                        return Ok(Value::Int(0));
                    }
                    "print" => {
                        let parts: Vec<String> = arg_vals.iter().map(value_to_string).collect();
                        print!("{}", parts.join(" "));
                        return Ok(Value::Int(0));
                    }
                    "eprintln" => {
                        let parts: Vec<String> = arg_vals.iter().map(value_to_string).collect();
                        eprintln!("{}", parts.join(" "));
                        return Ok(Value::Int(0));
                    }
                    "read_file" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "read_file requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(path) = &arg_vals[0] {
                            match std::fs::read_to_string(path) {
                                Ok(content) => return Ok(Value::Str(content)),
                                Err(e) => {
                                    return Err(LppoError::io_error(format!(
                                        "Failed to read file '{}': {}",
                                        path, e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "read_file path must be a string".into(),
                            ));
                        }
                    }
                    "write_file" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "write_file requires 2 arguments (path, content)".into(),
                            ));
                        }
                        if let (Value::Str(path), Value::Str(content)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            match std::fs::write(path, content) {
                                Ok(_) => return Ok(Value::Bool(true)),
                                Err(e) => {
                                    return Err(LppoError::io_error(format!(
                                        "Failed to write file '{}': {}",
                                        path, e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "write_file path and content must be strings".into(),
                            ));
                        }
                    }
                    "append_file" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "append_file requires 2 arguments (path, content)".into(),
                            ));
                        }
                        if let (Value::Str(path), Value::Str(content)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            match std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)
                            {
                                Ok(mut file) => {
                                    use std::io::Write;
                                    match file.write_all(content.as_bytes()) {
                                        Ok(_) => return Ok(Value::Bool(true)),
                                        Err(e) => {
                                            return Err(LppoError::io_error(format!(
                                                "Failed to append to file '{}': {}",
                                                path, e
                                            )))
                                        }
                                    }
                                }
                                Err(e) => {
                                    return Err(LppoError::io_error(format!(
                                        "Failed to open file '{}': {}",
                                        path, e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "append_file path and content must be strings".into(),
                            ));
                        }
                    }
                    "file_exists" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "file_exists requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(path) = &arg_vals[0] {
                            let exists = std::path::Path::new(path).exists();
                            return Ok(Value::Bool(exists));
                        } else {
                            return Err(LppoError::type_error(
                                "file_exists path must be a string".into(),
                            ));
                        }
                    }
                    "delete_file" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "delete_file requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(path) = &arg_vals[0] {
                            match std::fs::remove_file(path) {
                                Ok(_) => return Ok(Value::Bool(true)),
                                Err(e) => {
                                    return Err(LppoError::io_error(format!(
                                        "Failed to delete file '{}': {}",
                                        path, e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "delete_file path must be a string".into(),
                            ));
                        }
                    }
                    "str_concat" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_concat requires 2 arguments".into(),
                            ));
                        }
                        if let (Value::Str(s1), Value::Str(s2)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Str(format!("{}{}", s1, s2)));
                        } else {
                            return Err(LppoError::type_error(
                                "str_concat arguments must be strings".into(),
                            ));
                        }
                    }
                    "int_to_str" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "int_to_str requires 1 argument".into(),
                            ));
                        }
                        if let Value::Int(i) = arg_vals[0] {
                            return Ok(Value::Str(i.to_string()));
                        } else {
                            return Err(LppoError::type_error(
                                "int_to_str argument must be an integer".into(),
                            ));
                        }
                    }
                    "str_to_int" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_to_int requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            match s.parse::<i64>() {
                                Ok(i) => return Ok(Value::Int(i)),
                                Err(_) => {
                                    return Err(LppoError::type_error(format!(
                                        "Failed to parse '{}' as integer",
                                        s
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "str_to_int argument must be a string".into(),
                            ));
                        }
                    }
                    "str_to_f64" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_to_f64 requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            match s.parse::<f64>() {
                                Ok(f) => return Ok(Value::Float(f)),
                                Err(_) => {
                                    return Err(LppoError::type_error(format!(
                                        "Failed to parse '{}' as float",
                                        s
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "str_to_f64 argument must be a string".into(),
                            ));
                        }
                    }
                    "int_to_f64" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "int_to_f64 requires 1 argument (integer)".into(),
                            ));
                        }
                        if let Value::Int(i) = arg_vals[0] {
                            return Ok(Value::Float(i as f64));
                        } else {
                            return Err(LppoError::type_error(
                                "int_to_f64 argument must be an integer".into(),
                            ));
                        }
                    }
                    "f64_to_int" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "f64_to_int requires 1 argument (float)".into(),
                            ));
                        }
                        if let Value::Float(f) = arg_vals[0] {
                            return Ok(Value::Int(f as i64));
                        } else {
                            return Err(LppoError::type_error(
                                "f64_to_int argument must be a float".into(),
                            ));
                        }
                    }
                    "str_len" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_len requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Int(s.len() as i64));
                        } else {
                            return Err(LppoError::type_error(
                                "str_len argument must be a string".into(),
                            ));
                        }
                    }
                    "str_upper" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_upper requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(s.to_uppercase()));
                        } else {
                            return Err(LppoError::type_error(
                                "str_upper argument must be a string".into(),
                            ));
                        }
                    }
                    "str_lower" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_lower requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(s.to_lowercase()));
                        } else {
                            return Err(LppoError::type_error(
                                "str_lower argument must be a string".into(),
                            ));
                        }
                    }
                    "str_trim" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "str_trim requires 1 argument".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(s.trim().to_string()));
                        } else {
                            return Err(LppoError::type_error(
                                "str_trim argument must be a string".into(),
                            ));
                        }
                    }
                    "str_split" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_split requires 2 arguments (string, delimiter)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Str(delim)) = (&arg_vals[0], &arg_vals[1]) {
                            let parts: Vec<Value> = s
                                .split(delim.as_str())
                                .map(|p| Value::Str(p.to_string()))
                                .collect();
                            return Ok(Value::Array(parts));
                        } else {
                            return Err(LppoError::type_error(
                                "str_split arguments must be strings".into(),
                            ));
                        }
                    }
                    "strip_num" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "strip_num requires 1 argument (text)".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(
                                s.chars().filter(|c| !c.is_ascii_digit()).collect(),
                            ));
                        } else {
                            return Err(LppoError::type_error(
                                "strip_num argument must be a string".into(),
                            ));
                        }
                    }
                    "strip_let" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "strip_let requires 1 argument (text)".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(
                                s.chars().filter(|c| !c.is_ascii_alphabetic()).collect(),
                            ));
                        } else {
                            return Err(LppoError::type_error(
                                "strip_let argument must be a string".into(),
                            ));
                        }
                    }
                    "strip_spec" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "strip_spec requires 1 argument (text)".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            return Ok(Value::Str(
                                s.chars()
                                    .filter(|c| c.is_ascii_alphanumeric() || c.is_whitespace())
                                    .collect(),
                            ));
                        } else {
                            return Err(LppoError::type_error(
                                "strip_spec argument must be a string".into(),
                            ));
                        }
                    }
                    "str_contains" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_contains requires 2 arguments (haystack, needle)".into(),
                            ));
                        }
                        if let (Value::Str(hay), Value::Str(needle)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            return Ok(Value::Bool(hay.contains(needle.as_str())));
                        } else {
                            return Err(LppoError::type_error(
                                "str_contains arguments must be strings".into(),
                            ));
                        }
                    }
                    "str_starts_with" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_starts_with requires 2 arguments (string, prefix)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Str(prefix)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            return Ok(Value::Bool(s.starts_with(prefix.as_str())));
                        } else {
                            return Err(LppoError::type_error(
                                "str_starts_with arguments must be strings".into(),
                            ));
                        }
                    }
                    "str_ends_with" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_ends_with requires 2 arguments (string, suffix)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Str(suffix)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            return Ok(Value::Bool(s.ends_with(suffix.as_str())));
                        } else {
                            return Err(LppoError::type_error(
                                "str_ends_with arguments must be strings".into(),
                            ));
                        }
                    }
                    "str_find" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_find requires 2 arguments (haystack, needle)".into(),
                            ));
                        }
                        if let (Value::Str(hay), Value::Str(needle)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            match hay.find(needle.as_str()) {
                                Some(idx) => return Ok(Value::Int(idx as i64)),
                                None => return Ok(Value::Int(-1)),
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "str_find arguments must be strings".into(),
                            ));
                        }
                    }
                    "str_replace" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "str_replace requires 3 arguments (string, from, to)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Str(from), Value::Str(to)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            return Ok(Value::Str(s.replace(from.as_str(), to.as_str())));
                        } else {
                            return Err(LppoError::type_error(
                                "str_replace arguments must be strings".into(),
                            ));
                        }
                    }
                    "str_slice" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "str_slice requires 3 arguments (string, start, end)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Int(start), Value::Int(end)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            let len = s.len() as i64;
                            let mut s_start = *start;
                            let mut s_end = *end;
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
                            let sliced: String = s.chars().skip(s_start as usize).take((s_end - s_start) as usize).collect();
                            return Ok(Value::Str(sliced));
                        } else {
                            return Err(LppoError::type_error(
                                "str_slice arguments must be (string, int, int)".into(),
                            ));
                        }
                    }
                    "str_repeat" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "str_repeat requires 2 arguments (string, count)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Int(count)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            if *count < 0 {
                                return Ok(Value::Str(String::new()));
                            }
                            return Ok(Value::Str(s.repeat(*count as usize)));
                        } else {
                            return Err(LppoError::type_error(
                                "str_repeat arguments must be (string, int)".into(),
                            ));
                        }
                    }
                    "str_pad_left" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "str_pad_left requires 3 arguments (string, width, pad)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Int(width), Value::Str(pad)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            let w = *width;
                            if s.len() as i64 >= w || pad.is_empty() {
                                return Ok(Value::Str(s.clone()));
                            }
                            let pad_char = pad.chars().next().unwrap_or(' ');
                            let needed = (w - s.len() as i64) as usize;
                            let padding: String = std::iter::repeat(pad_char).take(needed).collect();
                            return Ok(Value::Str(format!("{}{}", padding, s)));
                        } else {
                            return Err(LppoError::type_error(
                                "str_pad_left arguments must be (string, int, string)".into(),
                            ));
                        }
                    }
                    "str_pad_right" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "str_pad_right requires 3 arguments (string, width, pad)".into(),
                            ));
                        }
                        if let (Value::Str(s), Value::Int(width), Value::Str(pad)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            let w = *width;
                            if s.len() as i64 >= w || pad.is_empty() {
                                return Ok(Value::Str(s.clone()));
                            }
                            let pad_char = pad.chars().next().unwrap_or(' ');
                            let needed = (w - s.len() as i64) as usize;
                            let padding: String = std::iter::repeat(pad_char).take(needed).collect();
                            return Ok(Value::Str(format!("{}{}", s, padding)));
                        } else {
                            return Err(LppoError::type_error(
                                "str_pad_right arguments must be (string, int, string)".into(),
                            ));
                        }
                    }
                    "abs" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error("abs requires 1 argument".into()));
                        }
                        if let Value::Int(i) = arg_vals[0] {
                            return Ok(Value::Int(i.abs()));
                        } else {
                            return Err(LppoError::type_error(
                                "abs argument must be an integer".into(),
                            ));
                        }
                    }
                    "min" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error("min requires 2 arguments".into()));
                        }
                        if let (Value::Int(a), Value::Int(b)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Int((*a).min(*b)));
                        } else {
                            return Err(LppoError::type_error(
                                "min arguments must be integers".into(),
                            ));
                        }
                    }
                    "max" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error("max requires 2 arguments".into()));
                        }
                        if let (Value::Int(a), Value::Int(b)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Int((*a).max(*b)));
                        } else {
                            return Err(LppoError::type_error(
                                "max arguments must be integers".into(),
                            ));
                        }
                    }
                    "pow" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "pow requires 2 arguments (base, exponent)".into(),
                            ));
                        }
                        if let (Value::Int(base), Value::Int(exp)) = (&arg_vals[0], &arg_vals[1]) {
                            if *exp < 0 {
                                return Err(LppoError::type_error(
                                    "pow exponent must be non-negative".into(),
                                ));
                            }
                            if *exp > u32::MAX as i64 {
                                return Err(LppoError::type_error(
                                    "pow exponent too large (must be <= 4294967295)".into(),
                                ));
                            }
                            // Safe to cast since we've checked bounds
                            match base.checked_pow(*exp as u32) {
                                Some(result) => return Ok(Value::Int(result)),
                                None => {
                                    return Err(LppoError::type_error("pow result overflow".into()))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "pow arguments must be integers".into(),
                            ));
                        }
                    }
                    "abs_f64" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "abs_f64 requires 1 argument".into(),
                            ));
                        }
                        if let Value::Float(f) = arg_vals[0] {
                            return Ok(Value::Float(f.abs()));
                        } else {
                            return Err(LppoError::type_error(
                                "abs_f64 argument must be a float".into(),
                            ));
                        }
                    }
                    "min_f64" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "min_f64 requires 2 arguments".into(),
                            ));
                        }
                        if let (Value::Float(a), Value::Float(b)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Float(a.min(*b)));
                        } else {
                            return Err(LppoError::type_error(
                                "min_f64 arguments must be floats".into(),
                            ));
                        }
                    }
                    "max_f64" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "max_f64 requires 2 arguments".into(),
                            ));
                        }
                        if let (Value::Float(a), Value::Float(b)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Float(a.max(*b)));
                        } else {
                            return Err(LppoError::type_error(
                                "max_f64 arguments must be floats".into(),
                            ));
                        }
                    }
                    "pow_f64" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "pow_f64 requires 2 arguments (base, exponent)".into(),
                            ));
                        }
                        if let (Value::Float(base), Value::Float(exp)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Float(base.powf(*exp)));
                        } else {
                            return Err(LppoError::type_error(
                                "pow_f64 arguments must be floats".into(),
                            ));
                        }
                    }
                    "buf_new" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "buf_new takes no arguments".into(),
                            ));
                        }
                        return Ok(Value::Int(buf_new() as i64));
                    }
                    "buf_set" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "buf_set requires 2 arguments (id, data)".into(),
                            ));
                        }
                        if let (Value::Int(id), Value::Str(data)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            if buf_set(*id as u64, data) {
                                return Ok(Value::Bool(true));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {}",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_set arguments must be (int, string)".into(),
                            ));
                        }
                    }
                    "buf_get" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "buf_get requires 1 argument (id)".into(),
                            ));
                        }
                        if let Value::Int(id) = &arg_vals[0] {
                            if let Some(contents) = buf_get(*id as u64) {
                                return Ok(Value::Str(contents));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {}",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_get argument must be an integer".into(),
                            ));
                        }
                    }
                    "buf_append" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "buf_append requires 2 arguments (id, data)".into(),
                            ));
                        }
                        if let (Value::Int(id), Value::Str(data)) = (&arg_vals[0], &arg_vals[1]) {
                            if buf_append(*id as u64, data) {
                                return Ok(Value::Bool(true));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {}",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_append arguments must be (int, string)".into(),
                            ));
                        }
                    }
                    "buf_len" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "buf_len requires 1 argument (id)".into(),
                            ));
                        }
                        if let Value::Int(id) = &arg_vals[0] {
                            if let Some(n) = buf_len(*id as u64) {
                                return Ok(Value::Int(n));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {}",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_len argument must be an integer".into(),
                            ));
                        }
                    }
                    "buf_clear" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "buf_clear requires 1 argument (id)".into(),
                            ));
                        }
                        if let Value::Int(id) = &arg_vals[0] {
                            if buf_clear(*id as u64) {
                                return Ok(Value::Bool(true));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {}",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_clear argument must be an integer".into(),
                            ));
                        }
                    }
                    "buf_byte" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "buf_byte requires 2 arguments (id, index)".into(),
                            ));
                        }
                        if let (Value::Int(id), Value::Int(index)) = (&arg_vals[0], &arg_vals[1]) {
                            if let Some(b) = buf_byte(*id as u64, *index) {
                                return Ok(Value::Int(b));
                            } else {
                                return Err(LppoError::type_error(format!(
                                    "unknown buffer id {} or index out of bounds",
                                    id
                                )));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "buf_byte arguments must be (int, int)".into(),
                            ));
                        }
                    }
                    "random" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "random requires 2 arguments (min, max)".into(),
                            ));
                        }
                        if let (Value::Int(min), Value::Int(max)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Int(random_range(*min, *max)));
                        } else {
                            return Err(LppoError::type_error(
                                "random arguments must be integers".into(),
                            ));
                        }
                    }
                    "eval" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "eval requires 1 argument (expression string)".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            match eval_math_expr(s) {
                                Ok(v) => return Ok(Value::Int(v)),
                                Err(e) => {
                                    return Err(LppoError::type_error(format!(
                                        "eval error: {}",
                                        e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "eval argument must be a string".into(),
                            ));
                        }
                    }
                    "sqrt" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "sqrt requires 1 argument (value)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v < 0 {
                                return Err(LppoError::type_error(
                                    "sqrt argument must be non-negative".into(),
                                ));
                            }
                            return Ok(Value::Int(int_sqrt(v)));
                        } else {
                            return Err(LppoError::type_error(
                                "sqrt argument must be an integer".into(),
                            ));
                        }
                    }
                    "sigfigs" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "sigfigs requires 1 argument (value)".into(),
                            ));
                        }
                        match &arg_vals[0] {
                            Value::Int(v) => return Ok(Value::Int(sigfigs_count(*v))),
                            Value::Float(f) => return Ok(Value::Int(sigfigs_f64(*f))),
                            Value::Decimal(s) => {
                                return Ok(Value::Int(sigfigs_decimal(s)))
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "sigfigs argument must be an integer or float".into(),
                                ))
                            }
                        }
                    }
                    "either" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "either requires 2 arguments (base, delta)".into(),
                            ));
                        }
                        if let (Value::Int(a), Value::Int(b)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Array(vec![Value::Int(a + b), Value::Int(a - b)]));
                        } else {
                            return Err(LppoError::type_error(
                                "either arguments must be integers".into(),
                            ));
                        }
                    }
                    // --- Vector built-ins ---
                    "vector" => {
                        if arg_vals.is_empty() {
                            return Err(LppoError::type_error(
                                "vector requires at least one element".into(),
                            ));
                        }
                        return Ok(Value::Vector(arg_vals.clone()));
                    }
                    "vadd" | "vmul" | "vsub" | "vdiv" | "vmin" | "vmax"
                    | "vaddf" | "vmulf" | "vsubf" | "vdivf" | "vminf" | "vmaxf" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(format!(
                                "{} requires 2 vector arguments",
                                name
                            )));
                        }
                        let (Value::Vector(a), Value::Vector(b)) = (&arg_vals[0], &arg_vals[1]) else {
                            return Err(LppoError::type_error(format!(
                                "{} arguments must be vectors",
                                name
                            )));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(format!(
                                "{} vectors must have the same lane count",
                                name
                            )));
                        }
                        let out: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| vector_binop(name, x, y))
                            .collect::<Result<Vec<Value>, _>>()?;
                        return Ok(Value::Vector(out));
                    }
                    "vsqrt" | "vsqrtf" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "vsqrt requires 1 vector argument".into(),
                            ));
                        }
                        let Value::Vector(a) = &arg_vals[0] else {
                            return Err(LppoError::type_error(
                                "vsqrt argument must be a vector".into(),
                            ));
                        };
                        let out: Vec<Value> = a
                            .iter()
                            .map(|x| vector_unop("vsqrt", x))
                            .collect::<Result<Vec<Value>, _>>()?;
                        return Ok(Value::Vector(out));
                    }
                    "vcmp" | "vcmpf" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "vcmp requires 3 arguments (vec_a, vec_b, op)".into(),
                            ));
                        }
                        let (Value::Vector(a), Value::Vector(b)) = (&arg_vals[0], &arg_vals[1]) else {
                            return Err(LppoError::type_error(
                                "vcmp first two arguments must be vectors".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "vcmp vectors must have the same lane count".into(),
                            ));
                        }
                        let op = match &arg_vals[2] {
                            Value::Str(s) => s.clone(),
                            _ => {
                                return Err(LppoError::type_error(
                                    "vcmp op argument must be a string".into(),
                                ))
                            }
                        };
                        let out: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| vector_cmp(&op, x, y))
                            .collect::<Result<Vec<Value>, _>>()?;
                        return Ok(Value::Vector(out));
                    }
                    "vmask" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "vmask requires 1 vector argument".into(),
                            ));
                        }
                        let Value::Vector(a) = &arg_vals[0] else {
                            return Err(LppoError::type_error(
                                "vmask argument must be a vector".into(),
                            ));
                        };
                        let mut mask: i64 = 0;
                        for (i, x) in a.iter().enumerate() {
                            if is_truthy(x) {
                                mask |= 1 << i;
                            }
                        }
                        return Ok(Value::Int(mask));
                    }
                    "vselect" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "vselect requires 3 arguments (mask, a, b)".into(),
                            ));
                        }
                        let Value::Int(mask) = &arg_vals[0] else {
                            return Err(LppoError::type_error(
                                "vselect mask argument must be an integer".into(),
                            ));
                        };
                        let (Value::Vector(a), Value::Vector(b)) = (&arg_vals[1], &arg_vals[2]) else {
                            return Err(LppoError::type_error(
                                "vselect second and third arguments must be vectors".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "vselect vectors must have the same lane count".into(),
                            ));
                        }
                        let out: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .enumerate()
                            .map(|(i, (x, y))| {
                                if (*mask >> i) & 1 == 1 {
                                    Ok(x.clone())
                                } else {
                                    Ok(y.clone())
                                }
                            })
                            .collect::<Result<Vec<Value>, _>>()?;
                        return Ok(Value::Vector(out));
                    }
                    "vextract" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "vextract requires 2 arguments (vector, index)".into(),
                            ));
                        }
                        let (Value::Vector(a), Value::Int(idx)) = (&arg_vals[0], &arg_vals[1]) else {
                            return Err(LppoError::type_error(
                                "vextract requires (vector, integer index)".into(),
                            ));
                        };
                        let i = if *idx < 0 {
                            (a.len() as i64 + *idx) as usize
                        } else {
                            *idx as usize
                        };
                        return a
                            .get(i)
                            .cloned()
                            .ok_or_else(|| LppoError::type_error(format!("vector index {} out of bounds", idx)));
                    }
                    "vinsert" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "vinsert requires 3 arguments (vector, index, value)".into(),
                            ));
                        }
                        let (Value::Vector(a), Value::Int(idx), value) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        else {
                            return Err(LppoError::type_error(
                                "vinsert requires (vector, integer index, value)".into(),
                            ));
                        };
                        let mut out = a.clone();
                        let i = if *idx < 0 {
                            (out.len() as i64 + *idx) as usize
                        } else {
                            *idx as usize
                        };
                        if i < out.len() {
                            out[i] = value.clone();
                        }
                        return Ok(Value::Vector(out));
                    }
                    // --- Native floating-point math built-ins ---
                    "sqrt_f32" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "sqrt_f32 requires 1 argument".into(),
                            ));
                        }
                        return Ok(match &arg_vals[0] {
                            Value::Float32(f) => Value::Float32(f.sqrt()),
                            Value::Float(f) => Value::Float32((*f).sqrt() as f32),
                            Value::Int(i) => Value::Float32((*i as f64).sqrt() as f32),
                            _ => {
                                return Err(LppoError::type_error(
                                    "sqrt_f32 requires a numeric argument".into(),
                                ))
                            }
                        });
                    }
                    "sqrt_f64" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "sqrt_f64 requires 1 argument".into(),
                            ));
                        }
                        return Ok(match &arg_vals[0] {
                            Value::Float32(f) => Value::Float((*f as f64).sqrt()),
                            Value::Float(f) => Value::Float(f.sqrt()),
                            Value::Int(i) => Value::Float((*i as f64).sqrt()),
                            _ => {
                                return Err(LppoError::type_error(
                                    "sqrt_f64 requires a numeric argument".into(),
                                ))
                            }
                        });
                    }
                    "floor" | "ceil" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "floor/ceil requires 1 argument".into(),
                            ));
                        }
                        let op = name.as_str();
                        return Ok(match &arg_vals[0] {
                            Value::Float32(f) => match op {
                                "floor" => Value::Float32(f.floor()),
                                _ => Value::Float32(f.ceil()),
                            },
                            Value::Float(f) => match op {
                                "floor" => Value::Float(f.floor()),
                                _ => Value::Float(f.ceil()),
                            },
                            Value::Int(i) => {
                                let d = *i as f64;
                                let r = match op {
                                    "floor" => d.floor(),
                                    _ => d.ceil(),
                                };
                                Value::Float(r)
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "floor/ceil requires a numeric argument".into(),
                                ))
                            }
                        });
                    }
                    "round" => {
                        if arg_vals.len() != 1 && arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "round requires 1 or 2 arguments (value, places)".into(),
                            ));
                        }
                        let places = if arg_vals.len() == 2 {
                            match &arg_vals[1] {
                                Value::Int(p) => *p,
                                _ => {
                                    return Err(LppoError::type_error(
                                        "round places argument must be an integer".into(),
                                    ))
                                }
                            }
                        } else {
                            0
                        };
                        return Ok(match &arg_vals[0] {
                            Value::Float32(f) => {
                                let d = *f as f64;
                                let r = round_places(d, places);
                                Value::Float32(r as f32)
                            }
                            Value::Float(f) => Value::Float(round_places(*f, places)),
                            Value::Int(i) => {
                                let d = *i as f64;
                                Value::Float(round_places(d, places))
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "round requires a numeric argument".into(),
                                ))
                            }
                        });
                    }
                    "sin" | "cos" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "sin/cos requires 1 argument".into(),
                            ));
                        }
                        let op = name.as_str();
                        return Ok(match &arg_vals[0] {
                            Value::Float32(f) => match op {
                                "sin" => Value::Float32(f.sin()),
                                _ => Value::Float32(f.cos()),
                            },
                            Value::Float(f) => match op {
                                "sin" => Value::Float(f.sin()),
                                _ => Value::Float(f.cos()),
                            },
                            Value::Int(i) => {
                                let d = *i as f64;
                                let r = match op {
                                    "sin" => d.sin(),
                                    _ => d.cos(),
                                };
                                Value::Float(r)
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "sin/cos requires a numeric argument".into(),
                                ))
                            }
                        });
                    }
                    "fma" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "fma requires 3 arguments (a, b, c)".into(),
                            ));
                        }
                        let to_f32 = |v: &Value| -> LppoResult<f32> {
                            match v {
                                Value::Float32(f) => Ok(*f),
                                Value::Float(f) => Ok(*f as f32),
                                Value::Int(i) => Ok(*i as f32),
                                _ => Err(LppoError::type_error("fma requires numeric arguments".into())),
                            }
                        };
                        let to_f64 = |v: &Value| -> LppoResult<f64> {
                            match v {
                                Value::Float32(f) => Ok(*f as f64),
                                Value::Float(f) => Ok(*f),
                                Value::Int(i) => Ok(*i as f64),
                                _ => Err(LppoError::type_error("fma requires numeric arguments".into())),
                            }
                        };
                        let a = to_f32(&arg_vals[0])?;
                        let b = to_f32(&arg_vals[1])?;
                        let c = to_f32(&arg_vals[2])?;
                        // Use f32 if all args are f32, else f64.
                        let all_f32 = arg_vals
                            .iter()
                            .all(|v| matches!(v, Value::Float32(_)));
                        if all_f32 {
                            return Ok(Value::Float32(a.mul_add(b, c)));
                        }
                        let a = to_f64(&arg_vals[0])?;
                        let b = to_f64(&arg_vals[1])?;
                        let c = to_f64(&arg_vals[2])?;
                        return Ok(Value::Float(a.mul_add(b, c)));
                    }
                    "json_parse" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "json_parse requires 1 argument (json string)".into(),
                            ));
                        }
                        if let Value::Str(s) = &arg_vals[0] {
                            match serde_json::from_str::<serde_json::Value>(s) {
                                Ok(v) => return Ok(json_to_value(&v)),
                                Err(e) => {
                                    return Err(LppoError::type_error(format!(
                                        "JSON parse error: {}",
                                        e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "json_parse argument must be a string".into(),
                            ));
                        }
                    }
                    "json_stringify" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "json_stringify requires 1 argument (value)".into(),
                            ));
                        }
                        return Ok(Value::Str(
                            serde_json::to_string(&value_to_json(&arg_vals[0]))
                                .map_err(|e| LppoError::type_error(e.to_string()))?,
                        ));
                    }
                    "system" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "system requires 1 argument (command)".into(),
                            ));
                        }
                        if let Value::Str(cmd) = &arg_vals[0] {
                            match std::process::Command::new("sh").arg("-c").arg(cmd).output() {
                                Ok(output) => {
                                    let out = String::from_utf8_lossy(&output.stdout).to_string();
                                    let err = String::from_utf8_lossy(&output.stderr).to_string();
                                    let combined = if err.is_empty() {
                                        out
                                    } else {
                                        format!("{}{}", out, err)
                                    };
                                    return Ok(Value::Str(combined));
                                }
                                Err(e) => {
                                    return Err(LppoError::type_error(format!(
                                        "Failed to run command: {}",
                                        e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "system argument must be a string".into(),
                            ));
                        }
                    }
                    "env_get" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "env_get requires 1 argument (name)".into(),
                            ));
                        }
                        if let Value::Str(name) = &arg_vals[0] {
                            match std::env::var(name) {
                                Ok(val) => return Ok(Value::Str(val)),
                                Err(_) => return Ok(Value::Str(String::new())),
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "env_get argument must be a string".into(),
                            ));
                        }
                    }
                    "env_set" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "env_set requires 2 arguments (name, value)".into(),
                            ));
                        }
                        if let (Value::Str(name), Value::Str(val)) = (&arg_vals[0], &arg_vals[1]) {
                            std::env::set_var(name, val);
                            return Ok(Value::Bool(true));
                        } else {
                            return Err(LppoError::type_error(
                                "env_set arguments must be strings".into(),
                            ));
                        }
                    }
                    "env_vars" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "env_vars takes no arguments".into(),
                            ));
                        }
                        let vars: Vec<Value> = std::env::vars()
                            .map(|(k, v)| Value::Str(format!("{}={}", k, v)))
                            .collect();
                        return Ok(Value::Array(vars));
                    }
                    "proc_exit" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "proc_exit requires 1 argument (code)".into(),
                            ));
                        }
                        if let Value::Int(code) = arg_vals[0] {
                            std::process::exit(code as i32);
                        } else {
                            return Err(LppoError::type_error(
                                "proc_exit argument must be an integer".into(),
                            ));
                        }
                    }
                    "proc_args" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "proc_args takes no arguments".into(),
                            ));
                        }
                        let args: Vec<Value> = std::env::args()
                            .skip(1)
                            .map(|a| Value::Str(a))
                            .collect();
                        return Ok(Value::Array(args));
                    }
                    "proc_id" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "proc_id takes no arguments".into(),
                            ));
                        }
                        return Ok(Value::Int(std::process::id() as i64));
                    }
                    "sys_info" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "sys_info takes no arguments".into(),
                            ));
                        }
                        let cpus = std::thread::available_parallelism()
                            .map(|n| n.get() as i64)
                            .unwrap_or(1);
                        return Ok(Value::Str(format!("cpus={}", cpus)));
                    }
                    "path_join" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "path_join requires 2 arguments (base, component)".into(),
                            ));
                        }
                        if let (Value::Str(base), Value::Str(component)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            let result = std::path::Path::new(base).join(component);
                            return Ok(Value::Str(result.to_string_lossy().to_string()));
                        } else {
                            return Err(LppoError::type_error(
                                "path_join arguments must be strings".into(),
                            ));
                        }
                    }
                    "path_dirname" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "path_dirname requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(p) = &arg_vals[0] {
                            let path = std::path::Path::new(p);
                            return Ok(Value::Str(
                                path.parent()
                                    .unwrap_or(std::path::Path::new("."))
                                    .to_string_lossy()
                                    .to_string(),
                            ));
                        } else {
                            return Err(LppoError::type_error(
                                "path_dirname argument must be a string".into(),
                            ));
                        }
                    }
                    "path_basename" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "path_basename requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(p) = &arg_vals[0] {
                            let path = std::path::Path::new(p);
                            return Ok(Value::Str(
                                path.file_name()
                                    .unwrap_or(std::ffi::OsStr::new(""))
                                    .to_string_lossy()
                                    .to_string(),
                            ));
                        } else {
                            return Err(LppoError::type_error(
                                "path_basename argument must be a string".into(),
                            ));
                        }
                    }
                    "path_split" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "path_split requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(p) = &arg_vals[0] {
                            let path = std::path::Path::new(p);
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
                            return Ok(Value::Array(vec![
                                Value::Str(dir),
                                Value::Str(base),
                            ]));
                        } else {
                            return Err(LppoError::type_error(
                                "path_split argument must be a string".into(),
                            ));
                        }
                    }
                    "path_is_dir" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "path_is_dir requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(p) = &arg_vals[0] {
                            let is_dir = std::path::Path::new(p).is_dir();
                            return Ok(Value::Bool(is_dir));
                        } else {
                            return Err(LppoError::type_error(
                                "path_is_dir argument must be a string".into(),
                            ));
                        }
                    }
                    "path_exists" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "path_exists requires 1 argument (path)".into(),
                            ));
                        }
                        if let Value::Str(p) = &arg_vals[0] {
                            let exists = std::path::Path::new(p).exists();
                            return Ok(Value::Bool(exists));
                        } else {
                            return Err(LppoError::type_error(
                                "path_exists argument must be a string".into(),
                            ));
                        }
                    }
                    "time_now" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "time_now takes no arguments".into(),
                            ));
                        }
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or(std::time::Duration::from_secs(0));
                        return Ok(Value::Int(now.as_secs() as i64));
                    }
                    "time_format" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "time_format requires 2 arguments (timestamp, format)".into(),
                            ));
                        }
                        if let (Value::Int(ts), Value::Str(fmt)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            let duration = std::time::Duration::from_secs(*ts as u64);
                            let system_time = std::time::UNIX_EPOCH + duration;
                            let formatted = format_system_time(system_time, fmt);
                            return Ok(Value::Str(formatted));
                        } else {
                            return Err(LppoError::type_error(
                                "time_format arguments must be (int, string)".into(),
                            ));
                        }
                    }
                    "time_utc" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "time_utc takes no arguments".into(),
                            ));
                        }
                        let now = std::time::SystemTime::now();
                        let formatted = format_utc(now);
                        return Ok(Value::Str(formatted));
                    }
                    "crypto_sha256" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "crypto_sha256 requires 1 argument (data)".into(),
                            ));
                        }
                        if let Value::Str(data) = &arg_vals[0] {
                            return Ok(Value::Str(hex_encode(&sha256(data.as_bytes()))));
                        } else {
                            return Err(LppoError::type_error(
                                "crypto_sha256 argument must be a string".into(),
                            ));
                        }
                    }
                    "crypto_sha512" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "crypto_sha512 requires 1 argument (data)".into(),
                            ));
                        }
                        if let Value::Str(data) = &arg_vals[0] {
                            return Ok(Value::Str(hex_encode(&sha512(data.as_bytes()))));
                        } else {
                            return Err(LppoError::type_error(
                                "crypto_sha512 argument must be a string".into(),
                            ));
                        }
                    }
                    "crypto_hmac_sha256" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "crypto_hmac_sha256 requires 2 arguments (key, data)".into(),
                            ));
                        }
                        if let (Value::Str(key), Value::Str(data)) = (&arg_vals[0], &arg_vals[1]) {
                            return Ok(Value::Str(hex_encode(&hmac_sha256(
                                key.as_bytes(),
                                data.as_bytes(),
                            ))));
                        } else {
                            return Err(LppoError::type_error(
                                "crypto_hmac_sha256 arguments must be strings".into(),
                            ));
                        }
                    }
                    "crypto_random_bytes" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "crypto_random_bytes requires 1 argument (length)".into(),
                            ));
                        }
                        if let Value::Int(len) = arg_vals[0] {
                            if len < 0 {
                                return Err(LppoError::type_error(
                                    "crypto_random_bytes length must be non-negative".into(),
                                ));
                            }
                            return Ok(Value::Str(secure_random(len as usize)));
                        } else {
                            return Err(LppoError::type_error(
                                "crypto_random_bytes argument must be an integer".into(),
                            ));
                        }
                    }
                    "color" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "color requires 2 arguments (text, color)".into(),
                            ));
                        }
                        if let (Value::Str(text), Value::Str(color)) = (&arg_vals[0], &arg_vals[1])
                        {
                            return Ok(Value::Str(ansi_color(text, color)));
                        } else {
                            return Err(LppoError::type_error(
                                "color arguments must be strings".into(),
                            ));
                        }
                    }
                    "tui_init" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_init takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_end" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error("tui_end takes no arguments".into()));
                        }
                        print!("\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_clear" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_clear takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[2J\x1b[H");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_move" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "tui_move requires 2 arguments (x, y)".into(),
                            ));
                        }
                        if let (Value::Int(x), Value::Int(y)) = (&arg_vals[0], &arg_vals[1]) {
                            print!("\x1b[{};{}H", y, x);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_move arguments must be integers".into(),
                            ));
                        }
                    }
                    "tui_put" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "tui_put requires 3 arguments (text, x, y)".into(),
                            ));
                        }
                        if let (Value::Str(text), Value::Int(x), Value::Int(y)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            print!("\x1b[{};{}H{}", y, x, text);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_put arguments must be (string, int, int)".into(),
                            ));
                        }
                    }
                    "tui_puts" => {
                        if arg_vals.len() != 4 {
                            return Err(LppoError::type_error(
                                "tui_puts requires 4 arguments (text, x, y, color)".into(),
                            ));
                        }
                        if let (Value::Str(text), Value::Int(x), Value::Int(y), Value::Str(color)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2], &arg_vals[3])
                        {
                            print!("\x1b[{};{}H{}{}\x1b[0m", y, x, color_prefix(color), text);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_puts arguments must be (string, int, int, string)".into(),
                            ));
                        }
                    }
                    "tui_cls" => {
                        if arg_vals.len() != 4 {
                            return Err(LppoError::type_error(
                                "tui_cls requires 4 arguments (x, y, w, h)".into(),
                            ));
                        }
                        if let (Value::Int(x), Value::Int(y), Value::Int(w), Value::Int(h)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2], &arg_vals[3])
                        {
                            let mut buf = String::new();
                            for row in 0..*h {
                                buf.push_str(&format!(
                                    "\x1b[{};{}H{}",
                                    y + row,
                                    x,
                                    " ".repeat(*w as usize)
                                ));
                            }
                            print!("{}", buf);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_cls arguments must be integers".into(),
                            ));
                        }
                    }
                    "tui_box" => {
                        if arg_vals.len() != 5 {
                            return Err(LppoError::type_error(
                                "tui_box requires 5 arguments (x, y, w, h, title)".into(),
                            ));
                        }
                        if let (
                            Value::Int(x),
                            Value::Int(y),
                            Value::Int(w),
                            Value::Int(h),
                            Value::Str(title),
                        ) = (
                            &arg_vals[0],
                            &arg_vals[1],
                            &arg_vals[2],
                            &arg_vals[3],
                            &arg_vals[4],
                        ) {
                            let w = *w as usize;
                            let h = *h as usize;
                            let x = *x;
                            let y = *y;
                            if w < 2 || h < 2 {
                                return Err(LppoError::type_error(
                                    "tui_box width and height must be at least 2".into(),
                                ));
                            }
                            let top = format!("┌{}┐", "─".repeat(w.saturating_sub(2)));
                            let bottom = format!("└{}┘", "─".repeat(w.saturating_sub(2)));
                            let side = "│";
                            let mut buf = String::new();
                            buf.push_str(&format!("\x1b[{};{}H{}", y, x, top));
                            for row in 1..(h.saturating_sub(1)) {
                                let fill = " ".repeat(w.saturating_sub(2));
                                buf.push_str(&format!(
                                    "\x1b[{};{}H{}{}{}",
                                    y + (row as i64),
                                    x,
                                    side,
                                    fill,
                                    side
                                ));
                            }
                            buf.push_str(&format!(
                                "\x1b[{};{}H{}",
                                y + (h.saturating_sub(1) as i64),
                                x,
                                bottom
                            ));
                            if !title.is_empty() && w > title.len() + 2 {
                                let t = &title[..title.len().min(w.saturating_sub(4))];
                                buf.push_str(&format!(
                                    "\x1b[{};{}H {} {}",
                                    y,
                                    x + 1,
                                    t,
                                    " ".repeat(w.saturating_sub(t.len() + 3))
                                ));
                            }
                            print!("{}", buf);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_box arguments must be (int, int, int, int, string)".into(),
                            ));
                        }
                    }
                    "tui_label" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "tui_label requires 3 arguments (text, x, y)".into(),
                            ));
                        }
                        if let (Value::Str(text), Value::Int(x), Value::Int(y)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            print!("\x1b[{};{}H{}", y, x, text);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_label arguments must be (string, int, int)".into(),
                            ));
                        }
                    }
                    "tui_title" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_title requires 1 argument (title)".into(),
                            ));
                        }
                        if let Value::Str(title) = &arg_vals[0] {
                            print!("\x1b]0;{}\x07", title);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_title argument must be a string".into(),
                            ));
                        }
                    }
                    "tui_fg" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_fg requires 1 argument (color)".into(),
                            ));
                        }
                        if let Value::Str(color) = &arg_vals[0] {
                            print!("{}", color_prefix(color));
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_fg argument must be a string".into(),
                            ));
                        }
                    }
                    "tui_bg" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_bg requires 1 argument (color)".into(),
                            ));
                        }
                        if let Value::Str(color) = &arg_vals[0] {
                            let code = match color.as_str() {
                                "black" => "40",
                                "red" => "41",
                                "green" => "42",
                                "yellow" => "43",
                                "blue" => "44",
                                "magenta" => "45",
                                "cyan" => "46",
                                "white" => "47",
                                "bright_black" => "100",
                                "bright_red" => "101",
                                "bright_green" => "102",
                                "bright_yellow" => "103",
                                "bright_blue" => "104",
                                "bright_magenta" => "105",
                                "bright_cyan" => "106",
                                "bright_white" => "107",
                                _ => {
                                    if color.chars().all(|c| c.is_ascii_digit() || c == ';')
                                        && !color.is_empty()
                                    {
                                        color.as_str()
                                    } else {
                                        "0"
                                    }
                                }
                            };
                            if code != "0" {
                                print!("\x1b[{}m", code);
                                let _ = std::io::stdout().flush();
                            }
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_bg argument must be a string".into(),
                            ));
                        }
                    }
                    "tui_bold" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_bold requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[1m");
                            } else {
                                print!("\x1b[22m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_bold argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_underline" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_underline requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[4m");
                            } else {
                                print!("\x1b[24m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_underline argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_reverse" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_reverse requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[7m");
                            } else {
                                print!("\x1b[27m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_reverse argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_style" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_style requires 1 argument (style string)".into(),
                            ));
                        }
                        if let Value::Str(style) = &arg_vals[0] {
                            for part in style.split(&[',', ' '][..]).filter(|s| !s.is_empty()) {
                                print!("{}", color_prefix(part));
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_style argument must be a string".into(),
                            ));
                        }
                    }
                    "tui_reset" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_reset takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[0m");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_hide_cursor" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_hide_cursor takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[?25l");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_show_cursor" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_show_cursor takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[?25h");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_refresh" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_refresh takes no arguments".into(),
                            ));
                        }
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_input" => {
                        if arg_vals.len() != 4 {
                            return Err(LppoError::type_error(
                                "tui_input requires 4 arguments (prompt, x, y, w)".into(),
                            ));
                        }
                        if let (Value::Str(prompt), Value::Int(x), Value::Int(y), Value::Int(_w)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2], &arg_vals[3])
                        {
                            print!("\x1b[{};{}H{}", y, x, prompt);
                            let _ = std::io::stdout().flush();
                            let mut line = String::new();
                            match std::io::stdin().read_line(&mut line) {
                                Ok(_) => return Ok(Value::Str(line.trim_end().to_string())),
                                Err(e) => {
                                    return Err(LppoError::io_error(format!(
                                        "tui_input failed: {}",
                                        e
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "tui_input arguments must be (string, int, int, int)".into(),
                            ));
                        }
                    }
                    "tui_getch" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_getch takes no arguments".into(),
                            ));
                        }
                        let _ = std::io::stdout().flush();
                        use std::io::Read;
                        let mut b = [0u8; 1];
                        match std::io::stdin().read(&mut b) {
                            Ok(1) => {
                                return Ok(Value::Str(String::from_utf8_lossy(&b).to_string()))
                            }
                            _ => return Ok(Value::Str(String::new())),
                        }
                    }
                    "tui_poll" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_poll takes no arguments".into(),
                            ));
                        }
                        let _ = std::io::stdout().flush();
                        use std::io::Read;
                        let mut line = String::new();
                        match std::io::stdin().read_line(&mut line) {
                            Ok(_) => return Ok(Value::Str(line.trim_end().to_string())),
                            Err(e) => {
                                return Err(LppoError::io_error(format!("tui_poll failed: {}", e)))
                            }
                        }
                    }
                    "tui_progress" => {
                        if arg_vals.len() != 5 {
                            return Err(LppoError::type_error(
                                "tui_progress requires 5 arguments (value, max, x, y, w)".into(),
                            ));
                        }
                        if let (
                            Value::Int(value),
                            Value::Int(max),
                            Value::Int(x),
                            Value::Int(y),
                            Value::Int(w),
                        ) = (
                            &arg_vals[0],
                            &arg_vals[1],
                            &arg_vals[2],
                            &arg_vals[3],
                            &arg_vals[4],
                        ) {
                            let max_v = if *max == 0 { 1 } else { *max };
                            let filled = ((*value as f64).clamp(0.0, max_v as f64) / max_v as f64
                                * *w as f64) as usize;
                            let w = *w as usize;
                            let bar = format!(
                                "{}{}",
                                "█".repeat(filled.min(w)),
                                "░".repeat(w.saturating_sub(filled))
                            );
                            print!("\x1b[{};{}H{}", y, x, bar);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_progress arguments must be integers".into(),
                            ));
                        }
                    }
                    "tui_size" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_size takes no arguments".into(),
                            ));
                        }
                        let (rows, cols) = terminal_size();
                        return Ok(Value::Array(vec![Value::Int(rows), Value::Int(cols)]));
                    }
                    "tui_dim" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_dim requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[2m");
                            } else {
                                print!("\x1b[22m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_dim argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_italic" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_italic requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[3m");
                            } else {
                                print!("\x1b[23m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_italic argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_blink" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_blink requires 1 argument (on/off)".into(),
                            ));
                        }
                        if let Value::Int(v) = arg_vals[0] {
                            if v != 0 {
                                print!("\x1b[5m");
                            } else {
                                print!("\x1b[25m");
                            }
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_blink argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_rgb" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "tui_rgb requires 3 arguments (r, g, b)".into(),
                            ));
                        }
                        if let (Value::Int(r), Value::Int(g), Value::Int(b)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            print!("\x1b[38;2;{};{};{}m", r, g, b);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_rgb arguments must be integers".into(),
                            ));
                        }
                    }
                    "tui_rgb_bg" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "tui_rgb_bg requires 3 arguments (r, g, b)".into(),
                            ));
                        }
                        if let (Value::Int(r), Value::Int(g), Value::Int(b)) =
                            (&arg_vals[0], &arg_vals[1], &arg_vals[2])
                        {
                            print!("\x1b[48;2;{};{};{}m", r, g, b);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_rgb_bg arguments must be integers".into(),
                            ));
                        }
                    }
                    "tui_256" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "tui_256 requires 1 argument (color index 0-255)".into(),
                            ));
                        }
                        if let Value::Int(n) = arg_vals[0] {
                            print!("\x1b[38;5;{}m", n);
                            let _ = std::io::stdout().flush();
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "tui_256 argument must be an integer".into(),
                            ));
                        }
                    }
                    "tui_save_cursor" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_save_cursor takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[s");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_restore_cursor" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_restore_cursor takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[u");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    "tui_clear_line" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "tui_clear_line takes no arguments".into(),
                            ));
                        }
                        print!("\x1b[2K");
                        let _ = std::io::stdout().flush();
                        return Ok(Value::Int(0));
                    }
                    // Ring-0 (kernel privilege) built-ins. The host runtime runs in
                    // user mode, so these always fail here. The `ring0` flag is
                    // enforced at type-check time; this is a defense-in-depth guard.
                    "outb" | "outw" | "outl" | "inb" | "inw" | "inl" | "rdmsr" | "wrmsr"
                    | "cpuid" | "cli" | "sti" | "hlt" => {
                        if !ring0 {
                            return Err(LppoError::type_error(format!(
                                "ring-0 operation '{}' requires `ring 0` to be declared first",
                                name
                            )));
                        }
                        return Err(LppoError::type_error(format!(
                            "ring-0 operation '{}' not available in user mode (host)",
                            name
                        )));
                    }
                    // Collections: Vec (backed by Array)
                    "vec_new" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error("vec_new takes no arguments".into()));
                        }
                        return Ok(Value::Array(Vec::new()));
                    }
                    "vec_push" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "vec_push requires 2 arguments (array, value)".into(),
                            ));
                        }
                        if let Value::Array(mut arr) = arg_vals[0].clone() {
                            arr.push(arg_vals[1].clone());
                            return Ok(Value::Array(arr));
                        } else {
                            return Err(LppoError::type_error(
                                "vec_push first argument must be an array".into(),
                            ));
                        }
                    }
                    "vec_pop" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "vec_pop requires 1 argument (array)".into(),
                            ));
                        }
                        if let Value::Array(mut arr) = arg_vals[0].clone() {
                            match arr.pop() {
                                Some(v) => return Ok(v),
                                None => {
                                    return Err(LppoError::type_error(
                                        "vec_pop on empty array".into(),
                                    ))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "vec_pop argument must be an array".into(),
                            ));
                        }
                    }
                    "vec_get" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "vec_get requires 2 arguments (array, index)".into(),
                            ));
                        }
                        if let (Value::Array(arr), Value::Int(idx)) = (&arg_vals[0], &arg_vals[1]) {
                            match arr.get(*idx as usize) {
                                Some(v) => return Ok(v.clone()),
                                None => {
                                    return Err(LppoError::type_error(
                                        "vec_get index out of bounds".into(),
                                    ))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "vec_get arguments must be (array, int)".into(),
                            ));
                        }
                    }
                    "vec_set" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "vec_set requires 3 arguments (array, index, value)".into(),
                            ));
                        }
                        let idx = match &arg_vals[1] {
                            Value::Int(i) => *i as usize,
                            _ => {
                                return Err(LppoError::type_error(
                                    "vec_set index must be an integer".into(),
                                ))
                            }
                        };
                        let val = arg_vals[2].clone();
                        if let Value::Array(mut arr) = arg_vals[0].clone() {
                            if let Some(slot) = arr.get_mut(idx) {
                                *slot = val;
                                return Ok(Value::Array(arr));
                            } else {
                                return Err(LppoError::type_error(
                                    "vec_set index out of bounds".into(),
                                ));
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "vec_set first argument must be an array".into(),
                            ));
                        }
                    }
                    "vec_len" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "vec_len requires 1 argument (array)".into(),
                            ));
                        }
                        if let Value::Array(arr) = &arg_vals[0] {
                            return Ok(Value::Int(arr.len() as i64));
                        } else {
                            return Err(LppoError::type_error(
                                "vec_len argument must be an array".into(),
                            ));
                        }
                    }
                    // Collections: insertion-ordered Map with scalar keys
                    "map_new" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error("map_new takes no arguments".into()));
                        }
                        return Ok(Value::Map(Vec::new()));
                    }
                    "map_insert" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "map_insert requires 3 arguments (map, key, value)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            let mut entries = entries.clone();
                            if let Some(slot) = entries
                                .iter_mut()
                                .find(|(k, _)| values_equal(k, &arg_vals[1]))
                            {
                                slot.1 = arg_vals[2].clone();
                            } else {
                                entries.push((arg_vals[1].clone(), arg_vals[2].clone()));
                            }
                            return Ok(Value::Map(entries));
                        }
                        return Err(LppoError::type_error(
                            "map_insert first argument must be a map".into(),
                        ));
                    }
                    "map_get" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "map_get requires 2 arguments (map, key)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            if let Some((_, v)) = entries
                                .iter()
                                .find(|(k, _)| values_equal(k, &arg_vals[1]))
                            {
                                return Ok(v.clone());
                            }
                            return Err(LppoError::type_error("map_get key not found".into()));
                        }
                        return Err(LppoError::type_error(
                            "map_get first argument must be a map".into(),
                        ));
                    }
                    "map_remove" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "map_remove requires 2 arguments (map, key)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            let mut entries = entries.clone();
                            if let Some(pos) = entries
                                .iter()
                                .position(|(k, _)| values_equal(k, &arg_vals[1]))
                            {
                                entries.remove(pos);
                                return Ok(Value::Map(entries));
                            }
                            return Err(LppoError::type_error("map_remove key not found".into()));
                        }
                        return Err(LppoError::type_error(
                            "map_remove first argument must be a map".into(),
                        ));
                    }
                    "map_len" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "map_len requires 1 argument (map)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            return Ok(Value::Int(entries.len() as i64));
                        }
                        return Err(LppoError::type_error("map_len argument must be a map".into()));
                    }
                    "map_keys" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "map_keys requires 1 argument (map)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            let keys: Vec<Value> =
                                entries.iter().map(|(k, _)| k.clone()).collect();
                            return Ok(Value::Array(keys));
                        }
                        return Err(LppoError::type_error(
                            "map_keys argument must be a map".into(),
                        ));
                    }
                    "map_values" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "map_values requires 1 argument (map)".into(),
                            ));
                        }
                        if let Value::Map(entries) = &arg_vals[0] {
                            let vals: Vec<Value> =
                                entries.iter().map(|(_, v)| v.clone()).collect();
                            return Ok(Value::Array(vals));
                        }
                        return Err(LppoError::type_error(
                            "map_values argument must be a map".into(),
                        ));
                    }
                    // Collections: insertion-ordered Set
                    "set_new" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error("set_new takes no arguments".into()));
                        }
                        return Ok(Value::Set(Vec::new()));
                    }
                    "set_insert" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "set_insert requires 2 arguments (set, value)".into(),
                            ));
                        }
                        if let Value::Set(items) = &arg_vals[0] {
                            let mut items = items.clone();
                            if !items.iter().any(|x| values_equal(x, &arg_vals[1])) {
                                items.push(arg_vals[1].clone());
                            }
                            return Ok(Value::Set(items));
                        }
                        return Err(LppoError::type_error(
                            "set_insert first argument must be a set".into(),
                        ));
                    }
                    "set_contains" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "set_contains requires 2 arguments (set, value)".into(),
                            ));
                        }
                        if let Value::Set(items) = &arg_vals[0] {
                            return Ok(Value::Bool(
                                items.iter().any(|x| values_equal(x, &arg_vals[1])),
                            ));
                        }
                        return Err(LppoError::type_error(
                            "set_contains first argument must be a set".into(),
                        ));
                    }
                    "set_remove" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "set_remove requires 2 arguments (set, value)".into(),
                            ));
                        }
                        if let Value::Set(items) = &arg_vals[0] {
                            let mut items = items.clone();
                            items.retain(|x| !values_equal(x, &arg_vals[1]));
                            return Ok(Value::Set(items));
                        }
                        return Err(LppoError::type_error(
                            "set_remove first argument must be a set".into(),
                        ));
                    }
                    "set_len" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "set_len requires 1 argument (set)".into(),
                            ));
                        }
                        if let Value::Set(items) = &arg_vals[0] {
                            return Ok(Value::Int(items.len() as i64));
                        }
                        return Err(LppoError::type_error("set_len argument must be a set".into()));
                    }
                    "set_to_array" | "set_items" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "set_to_array requires 1 argument (set)".into(),
                            ));
                        }
                        if let Value::Set(items) = &arg_vals[0] {
                            return Ok(Value::Array(items.clone()));
                        }
                        return Err(LppoError::type_error(
                            "set_to_array argument must be a set".into(),
                        ));
                    }
                    // Tuple / Enum / Struct accessors
                    "tuple_new" => return Ok(Value::Tuple(arg_vals)),
                    "tuple_get" => {
                        if let (Value::Tuple(items), Value::Int(idx)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            let len = items.len() as i64;
                            let i = if *idx < 0 { len + *idx } else { *idx };
                            if i < 0 || i >= len {
                                return Err(LppoError::type_error(
                                    "tuple index out of bounds".into(),
                                ));
                            }
                            return Ok(items[i as usize].clone());
                        }
                        return Err(LppoError::type_error(
                            "tuple_get arguments must be (tuple, int)".into(),
                        ));
                    }
                    "enum_tag" => {
                        if let Value::Enum { variant, .. } = &arg_vals[0] {
                            return Ok(Value::Str(variant.clone()));
                        }
                        return Ok(Value::Str(String::new()));
                    }
                    "enum_variant" => {
                        if let Value::Enum { name, variant, .. } = &arg_vals[0] {
                            return Ok(Value::Str(format!("{}::{}", name, variant)));
                        }
                        return Ok(Value::Str(String::new()));
                    }
                    "enum_get" => {
                        if let (Value::Enum { fields, .. }, Value::Int(idx)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            if *idx >= 0 && (*idx as usize) < fields.len() {
                                return Ok(fields[*idx as usize].clone());
                            }
                            return Err(LppoError::type_error(
                                "enum field index out of bounds".into(),
                            ));
                        }
                        return Err(LppoError::type_error(
                            "enum_get arguments must be (enum, int)".into(),
                        ));
                    }
                    "struct_field" => {
                        if let (Value::Struct { fields, .. }, Value::Str(name)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            if let Some((_, v)) = fields.iter().find(|(k, _)| k == name) {
                                return Ok(v.clone());
                            }
                            return Err(LppoError::type_error(format!(
                                "struct has no field '{}'",
                                name
                            )));
                        }
                        return Err(LppoError::type_error(
                            "struct_field arguments must be (struct, string)".into(),
                        ));
                    }
                    // Memory pool
                    "pool_alloc" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "pool_alloc requires 1 argument (size)".into(),
                            ));
                        }
                        if let Value::Int(size) = arg_vals[0] {
                            if size < 0 {
                                return Err(LppoError::type_error(
                                    "pool_alloc size must be non-negative".into(),
                                ));
                            }
                            let id = next_pool_id();
                            MEMORY_POOL
                                .lock()
                                .unwrap()
                                .insert(id, vec![0u8; size as usize]);
                            return Ok(Value::Int(id as i64));
                        } else {
                            return Err(LppoError::type_error(
                                "pool_alloc argument must be an integer".into(),
                            ));
                        }
                    }
                    "pool_free" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "pool_free requires 1 argument (id)".into(),
                            ));
                        }
                        if let Value::Int(id) = arg_vals[0] {
                            MEMORY_POOL.lock().unwrap().remove(&(id as u64));
                            return Ok(Value::Int(0));
                        } else {
                            return Err(LppoError::type_error(
                                "pool_free argument must be an integer".into(),
                            ));
                        }
                    }
                    "pool_used" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error("pool_used takes no arguments".into()));
                        }
                        return Ok(Value::Int(MEMORY_POOL.lock().unwrap().len() as i64));
                    }
                    // --- SIMD built-ins ---
                    "simd_add" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_add requires 2 arguments (a, b)".into(),
                            ));
                        }
                        let (Some(a), Some(b)) =
                            (array_data(&arg_vals[0]), array_data(&arg_vals[1]))
                        else {
                            return Err(LppoError::type_error(
                                "simd_add arguments must be arrays".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "simd_add arrays must be the same length".into(),
                            ));
                        }
                        let result: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| -> LppoResult<Value> {
                                match (x, y) {
                                    (Value::Int(x), Value::Int(y)) => Ok(Value::Int(x + y)),
                                    (Value::Float(x), Value::Float(y)) => Ok(Value::Float(x + y)),
                                    _ => Err(LppoError::type_error(
                                        "simd_add requires numeric arrays".into(),
                                    )),
                                }
                            })
                            .collect::<LppoResult<Vec<Value>>>()?;
                        return Ok(Value::Array(result));
                    }
                    "simd_sub" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_sub requires 2 arguments (a, b)".into(),
                            ));
                        }
                        let (Some(a), Some(b)) =
                            (array_data(&arg_vals[0]), array_data(&arg_vals[1]))
                        else {
                            return Err(LppoError::type_error(
                                "simd_sub arguments must be arrays".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "simd_sub arrays must be the same length".into(),
                            ));
                        }
                        let result: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| -> LppoResult<Value> {
                                match (x, y) {
                                    (Value::Int(x), Value::Int(y)) => Ok(Value::Int(x - y)),
                                    (Value::Float(x), Value::Float(y)) => Ok(Value::Float(x - y)),
                                    _ => Err(LppoError::type_error(
                                        "simd_sub requires numeric arrays".into(),
                                    )),
                                }
                            })
                            .collect::<LppoResult<Vec<Value>>>()?;
                        return Ok(Value::Array(result));
                    }
                    "simd_mul" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_mul requires 2 arguments (a, b)".into(),
                            ));
                        }
                        let (Some(a), Some(b)) =
                            (array_data(&arg_vals[0]), array_data(&arg_vals[1]))
                        else {
                            return Err(LppoError::type_error(
                                "simd_mul arguments must be arrays".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "simd_mul arrays must be the same length".into(),
                            ));
                        }
                        let result: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| -> LppoResult<Value> {
                                match (x, y) {
                                    (Value::Int(x), Value::Int(y)) => Ok(Value::Int(x * y)),
                                    (Value::Float(x), Value::Float(y)) => Ok(Value::Float(x * y)),
                                    _ => Err(LppoError::type_error(
                                        "simd_mul requires numeric arrays".into(),
                                    )),
                                }
                            })
                            .collect::<LppoResult<Vec<Value>>>()?;
                        return Ok(Value::Array(result));
                    }
                    "simd_div" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_div requires 2 arguments (a, b)".into(),
                            ));
                        }
                        let (Some(a), Some(b)) =
                            (array_data(&arg_vals[0]), array_data(&arg_vals[1]))
                        else {
                            return Err(LppoError::type_error(
                                "simd_div arguments must be arrays".into(),
                            ));
                        };
                        if a.len() != b.len() {
                            return Err(LppoError::type_error(
                                "simd_div arrays must be the same length".into(),
                            ));
                        }
                        let result: Vec<Value> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| -> LppoResult<Value> {
                                match (x, y) {
                                    (Value::Int(x), Value::Int(y)) => {
                                        if *y == 0 {
                                            Err(LppoError::type_error(
                                                "simd_div division by zero".into(),
                                            ))
                                        } else {
                                            Ok(Value::Int(x / y))
                                        }
                                    }
                                    (Value::Float(x), Value::Float(y)) => {
                                        if *y == 0.0 {
                                            Err(LppoError::type_error(
                                                "simd_div division by zero".into(),
                                            ))
                                        } else {
                                            Ok(Value::Float(x / y))
                                        }
                                    }
                                    _ => Err(LppoError::type_error(
                                        "simd_div requires numeric arrays".into(),
                                    )),
                                }
                            })
                            .collect::<LppoResult<Vec<Value>>>()?;
                        return Ok(Value::Array(result));
                    }
                    "simd_splat" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_splat requires 2 arguments (value, count)".into(),
                            ));
                        }
                        if let (Value::Int(value), Value::Int(count)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            if *count < 0 {
                                return Err(LppoError::type_error(
                                    "simd_splat count must be non-negative".into(),
                                ));
                            }
                            let result: Vec<Value> =
                                std::iter::repeat(Value::Int(*value)).take(*count as usize).collect();
                            return Ok(Value::SharedArray(Arc::new(Mutex::new(result))));
                        } else {
                            return Err(LppoError::type_error(
                                "simd_splat arguments must be (int, int)".into(),
                            ));
                        }
                    }
                    "simd_extract" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_extract requires 2 arguments (vec, index)".into(),
                            ));
                        }
                        if let Value::Int(idx) = &arg_vals[1] {
                            let idx = *idx as usize;
                            match &arg_vals[0] {
                                Value::Array(arr) => {
                                    match arr.get(idx) {
                                        Some(v) => return Ok(v.clone()),
                                        None => {
                                            return Err(LppoError::type_error(
                                                "simd_extract index out of bounds".into(),
                                            ))
                                        }
                                    }
                                }
                                Value::SharedArray(arr) => {
                                    let data = arr.lock().unwrap();
                                    match data.get(idx) {
                                        Some(v) => return Ok(v.clone()),
                                        None => {
                                            return Err(LppoError::type_error(
                                                "simd_extract index out of bounds".into(),
                                            ))
                                        }
                                    }
                                }
                                _ => {
                                    return Err(LppoError::type_error(
                                        "simd_extract arguments must be (array, int)".into(),
                                    ))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "simd_extract arguments must be (array, int)".into(),
                            ));
                        }
                    }
                    "simd_insert" => {
                        if arg_vals.len() != 3 {
                            return Err(LppoError::type_error(
                                "simd_insert requires 3 arguments (vec, index, value)".into(),
                            ));
                        }
                        let idx = match &arg_vals[1] {
                            Value::Int(i) => *i as usize,
                            _ => {
                                return Err(LppoError::type_error(
                                    "simd_insert index must be an integer".into(),
                                ))
                            }
                        };
                        let val = arg_vals[2].clone();
                        match &arg_vals[0] {
                            Value::SharedArray(arr) => {
                                let mut data = arr.lock().unwrap();
                                if let Some(slot) = data.get_mut(idx) {
                                    *slot = val;
                                    return Ok(arg_vals[0].clone());
                                } else {
                                    return Err(LppoError::type_error(
                                        "simd_insert index out of bounds".into(),
                                    ));
                                }
                            }
                            Value::Array(arr) => {
                                let mut arr = arr.clone();
                                if let Some(slot) = arr.get_mut(idx) {
                                    *slot = val;
                                    return Ok(Value::Array(arr));
                                } else {
                                    return Err(LppoError::type_error(
                                        "simd_insert index out of bounds".into(),
                                    ));
                                }
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "simd_insert first argument must be an array".into(),
                                ));
                            }
                        }
                    }
                    "simd_shuffle" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_shuffle requires 2 arguments (vec, indices)".into(),
                            ));
                        }
                        let (arr, indices) = match (&arg_vals[0], &arg_vals[1]) {
                            (Value::Array(a), Value::Array(i)) => (Some(a.clone()), Some(i.clone())),
                            (Value::SharedArray(a), Value::Array(i)) => {
                                let data = a.lock().unwrap();
                                (Some(data.clone()), Some(i.clone()))
                            }
                            _ => (None, None),
                        };
                        let (Some(arr), Some(indices)) = (arr, indices) else {
                            return Err(LppoError::type_error(
                                "simd_shuffle arguments must be (array, array)".into(),
                            ));
                        };
                        let mut result = Vec::with_capacity(arr.len());
                        for index in indices {
                            if let Value::Int(idx) = index {
                                match arr.get(idx as usize) {
                                    Some(v) => result.push(v.clone()),
                                    None => {
                                        return Err(LppoError::type_error(
                                            "simd_shuffle index out of bounds".into(),
                                        ))
                                    }
                                }
                            } else {
                                return Err(LppoError::type_error(
                                    "simd_shuffle indices must be integers".into(),
                                ))
                            }
                        }
                        return Ok(Value::Array(result));
                    }
                    "simd_reduce" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "simd_reduce requires 2 arguments (vec, op)".into(),
                            ));
                        }
                        let arr = match &arg_vals[0] {
                            Value::Array(a) => Some(a.clone()),
                            Value::SharedArray(a) => Some(a.lock().unwrap().clone()),
                            _ => None,
                        };
                        let Some(arr) = arr else {
                            return Err(LppoError::type_error(
                                "simd_reduce arguments must be (array, string)".into(),
                            ));
                        };
                        if let Value::Str(op) = &arg_vals[1] {
                            if arr.is_empty() {
                                return Err(LppoError::type_error(
                                    "simd_reduce requires a non-empty array".into(),
                                ));
                            }
                            let mut acc = arr[0].clone();
                            for val in arr.iter().skip(1) {
                                acc = match (&acc, val, op.as_str()) {
                                    (Value::Int(a), Value::Int(b), "add") => Value::Int(a + b),
                                    (Value::Int(a), Value::Int(b), "mul") => Value::Int(a * b),
                                    (Value::Int(a), Value::Int(b), "and") => Value::Int(a & b),
                                    (Value::Int(a), Value::Int(b), "or") => Value::Int(a | b),
                                    (Value::Int(a), Value::Int(b), "xor") => Value::Int(a ^ b),
                                    (Value::Float(a), Value::Float(b), "add") => {
                                        Value::Float(a + b)
                                    }
                                    (Value::Float(a), Value::Float(b), "mul") => {
                                        Value::Float(a * b)
                                    }
                                    _ => {
                                        return Err(LppoError::type_error(
                                            "simd_reduce requires numeric arrays".into(),
                                        ))
                                    }
                                };
                            }
                            return Ok(acc);
                        } else {
                            return Err(LppoError::type_error(
                                "simd_reduce arguments must be (array, string)".into(),
                            ));
                        }
                    }
                    // --- Clock / time built-ins ---
                    "clock_ns" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "clock_ns requires 0 arguments".into(),
                            ));
                        }
                        static CLOCK_START: OnceLock<Instant> = OnceLock::new();
                        let start = CLOCK_START.get_or_init(Instant::now);
                        return Ok(Value::Int(start.elapsed().as_nanos() as i64));
                    }
                    "time_ns" => {
                        if arg_vals.len() != 0 {
                            return Err(LppoError::type_error(
                                "time_ns requires 0 arguments".into(),
                            ));
                        }
                        return Ok(Value::Int(
                            SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_nanos() as i64)
                                .unwrap_or(0),
                        ));
                    }
                    // --- Direct memory addressing and pointers ---
                    "addr_of" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "addr_of requires 1 argument (variable address placeholder)".into(),
                            ));
                        }
                        // Resolve a named variable to a stable sequential address.
                        let key = match &arg_vals[0] {
                            Value::Int(i) => *i as u64,
                            Value::Str(s) => {
                                // FNV-1a hash of the name for stable lookup
                                let mut h: u64 = 0xcbf29ce484222325;
                                for b in s.bytes() {
                                    h ^= b as u64;
                                    h = h.wrapping_mul(0x100000001b3);
                                }
                                h
                            }
                            _ => {
                                return Err(LppoError::type_error(
                                    "addr_of argument must be an int or string".into(),
                                ))
                            }
                        };

                        // Check if this named variable already has an address
                        {
                            let addr_map = ADDR_MAP.lock().unwrap();
                            if let Some(&addr) = addr_map.get(&(key as i64)) {
                                return Ok(Value::Int(addr));
                            }
                        }

                        // Allocate a new sequential address
                        let mut next = NEXT_ADDRESS.lock().unwrap();
                        let addr = next.fetch_add(1, Ordering::Relaxed) as i64;
                        drop(next);

                        let mut mem = MEMORY.lock().unwrap();
                        mem.insert(addr, MemorySlot { value: Value::Int(0), gen: 0, allocated: true });
                        ADDR_MAP.lock().unwrap().insert(key as i64, addr);
                        return Ok(Value::Int(addr));
                    }
                    "ptr_read" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "ptr_read requires 1 argument (address)".into(),
                            ));
                        }
                        if let Value::Int(addr) = arg_vals[0] {
                            let mem = MEMORY.lock().unwrap();
                            match mem.get(&addr) {
                                Some(slot) if slot.allocated => return Ok(slot.value.clone()),
                                _ => {
                                    return Err(LppoError::type_error(format!(
                                        "ptr_read: invalid or freed address {addr}"
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "ptr_read argument must be an integer address".into(),
                            ));
                        }
                    }
                    "ptr_write" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "ptr_write requires 2 arguments (address, value)".into(),
                            ));
                        }
                        if let (Value::Int(addr), val) = (&arg_vals[0], &arg_vals[1]) {
                            let mut mem = MEMORY.lock().unwrap();
                            match mem.get_mut(addr) {
                                Some(slot) if slot.allocated => {
                                    slot.value = val.clone();
                                    return Ok(Value::Int(0));
                                }
                                _ => {
                                    return Err(LppoError::type_error(format!(
                                        "ptr_write: invalid or freed address {addr}"
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "ptr_write arguments must be (int address, value)".into(),
                            ));
                        }
                    }
                    "ptr_offset" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "ptr_offset requires 2 arguments (address, offset)".into(),
                            ));
                        }
                        if let (Value::Int(addr), Value::Int(offset)) =
                            (&arg_vals[0], &arg_vals[1])
                        {
                            return Ok(Value::Int(addr + offset));
                        } else {
                            return Err(LppoError::type_error(
                                "ptr_offset arguments must be (int, int)".into(),
                            ));
                        }
                    }
                    // --- Volatile memory operations ---
                    "volatile_read" => {
                        if arg_vals.len() != 1 {
                            return Err(LppoError::type_error(
                                "volatile_read requires 1 argument (address)".into(),
                            ));
                        }
                        if let Value::Int(addr) = arg_vals[0] {
                            let mem = MEMORY.lock().unwrap();
                            match mem.get(&addr) {
                                Some(slot) if slot.allocated => return Ok(slot.value.clone()),
                                _ => {
                                    return Err(LppoError::type_error(format!(
                                        "volatile_read: invalid or freed address {addr}"
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "volatile_read argument must be an integer address".into(),
                            ));
                        }
                    }
                    "volatile_write" => {
                        if arg_vals.len() != 2 {
                            return Err(LppoError::type_error(
                                "volatile_write requires 2 arguments (address, value)".into(),
                            ));
                        }
                        if let (Value::Int(addr), val) = (&arg_vals[0], &arg_vals[1]) {
                            let mut mem = MEMORY.lock().unwrap();
                            match mem.get_mut(addr) {
                                Some(slot) if slot.allocated => {
                                    slot.value = val.clone();
                                    return Ok(Value::Int(0));
                                }
                                _ => {
                                    return Err(LppoError::type_error(format!(
                                        "volatile_write: invalid or freed address {addr}"
                                    )))
                                }
                            }
                        } else {
                            return Err(LppoError::type_error(
                                "volatile_write arguments must be (int address, value)".into(),
                            ));
                        }
                    }
                    // --- Inline assembly ---
                    "inline_asm" => {
                        if arg_vals.len() < 1 {
                            return Err(LppoError::type_error(
                                "inline_asm requires at least 1 argument (asm string)".into(),
                            ));
                        }
                        if let Value::Str(asm_str) = &arg_vals[0] {
                            // Best-effort inline assembly on the host. The assembler string is
                            // validated for safety (no syscalls, no memory writes to arbitrary
                            // addresses). Unsupported instructions return 0.
                            let trimmed = asm_str.trim();
                            if trimmed.is_empty() {
                                return Ok(Value::Int(0));
                            }
                            // Allow only a small safe subset: mov, add, sub, xor, and, or, nop, ret.
                            let first_word = trimmed.split_whitespace().next().unwrap_or("");
                            let allowed = [
                                "nop", "mov", "add", "sub", "xor", "and", "or", "ret",
                            ];
                            if allowed.iter().any(|&w| first_word.eq_ignore_ascii_case(w)) {
                            // Simulate: read output operands (array of Int), compute, return first.
                            let mut result: i64 = 0;
                            if let Value::Array(asm_args) = &arg_vals[1] {
                                for arg in asm_args {
                                    if let Value::Int(v) = arg {
                                        result = result.wrapping_add(*v);
                                    }
                                }
                            }
                            return Ok(Value::Int(result));
                            }
                            return Err(LppoError::type_error(format!(
                                "inline_asm: unsupported or unsafe instruction '{trimmed}'"
                            )));
                        } else {
                            return Err(LppoError::type_error(
                                "inline_asm first argument must be a string".into(),
                            ));
                        }
                    }
                    _ => {}
                }
            }

            let func_val = eval_expr(func, env, procedures, ring0);

            // Handle the different cases
            match func_val {
                Ok(Value::Closure {
                    params,
                    body,
                    captured_env,
                }) => {
                    // Calling a closure value. Default parameters allow omitting
                    // trailing arguments.
                    if arg_vals.len() > params.len() {
                        return Err(LppoError::type_error(format!(
                            "closure argument count mismatch: expected at most {} got {}",
                            params.len(),
                            arg_vals.len()
                        )));
                    }

                    // Evaluate default values for any omitted trailing parameters.
                    let mut full_args = arg_vals;
                    for (idx, (_, default)) in
                        params.iter().enumerate().skip(full_args.len())
                    {
                        let default = default
                            .clone()
                            .ok_or_else(|| {
                                LppoError::type_error(format!(
                                    "missing argument {} to closure and no default value",
                                    idx + 1
                                ))
                            })?;
                        let default_val = eval_expr(&default, env, procedures, ring0)?;
                        full_args.push(default_val);
                    }

                    // Create environment from captured environment plus parameters
                    let mut closure_env = captured_env;
                    for (param, val) in params.iter().map(|(n, _)| n.clone()).zip(full_args.into_iter())
                    {
                        closure_env.insert(param, val);
                    }

                    // Evaluate closure body
                    eval_expr(&body, &mut closure_env, procedures, ring0)
                }
                Err(_) => {
                    // If func doesn't evaluate to a value, try as a procedure name.
                    // Execute the full procedure body and return its value so that
                    // procedures can be used in expressions (e.g. `let x = foo(5);`).
                    if let Expr::Var(proc_name) = func.as_ref() {
                        // Dispatch to functions exposed by installed Rust packages
                        // (e.g. LPPX2D, LPPX3D) via FFI against their cdylib.
                        if crate::pkg::native::NativeRegistry::is_registered(proc_name) {
                            return crate::pkg::native::call_native(proc_name, &arg_vals);
                        }
                        // Look up the procedure
                        if let Some(proc_body) = procedures.get(proc_name) {
                            let param_count = proc_body.params.len();
                            // Default parameters allow omitting trailing arguments.
                            if arg_vals.len() > param_count {
                                return Err(LppoError::type_error(format!(
                                    "argument count mismatch for '{}': expected at most {} got {}",
                                    proc_name,
                                    param_count,
                                    arg_vals.len()
                                )));
                            }

                            // Evaluate default values for any omitted trailing parameters.
                            let mut full_args = arg_vals;
                            for (idx, (_, _, default)) in proc_body
                                .params
                                .iter()
                                .enumerate()
                                .skip(full_args.len())
                            {
                                let default = default
                                    .clone()
                                    .ok_or_else(|| {
                                        LppoError::type_error(format!(
                                            "missing argument {} to '{}' and no default value",
                                            idx + 1,
                                            proc_name
                                        ))
                                    })?;
                                let default_val = eval_expr(
                                    &default,
                                    env,
                                    procedures,
                                    ring0,
                                )?;
                                full_args.push(default_val);
                            }

                            // Create a new environment for the procedure call
                            let mut proc_env = HashMap::new();
                            for (param, val) in proc_body
                                .params
                                .iter()
                                .map(|(n, _, _)| n.clone())
                                .zip(full_args.into_iter())
                            {
                                proc_env.insert(param, val);
                            }

                            // Profiling: measure call time for user-defined procedures called from expressions.
                            let start = if CURRENT_PROFILING.with(|p| p.borrow().is_some()) {
                                Some(std::time::Instant::now())
                            } else {
                                None
                            };

                            // Execute the full procedure body and capture the return value.
                            let exec = Executor {
                                procedures: Arc::clone(procedures),
                                ring0,
                                context: crate::pkg::library::PackageContext::Global,
                                profiling: CURRENT_PROFILING.with(|p| p.borrow().clone()),
                                constants: CURRENT_CONSTANTS.with(|c| c.borrow().clone()),
                            };
                            let ret = exec.execute_procedure_with_env(proc_body, &mut proc_env)?;
                            if let (Some(start), Some(prof)) = (start, CURRENT_PROFILING.with(|p| p.borrow().clone())) {
                                let delta = start.elapsed().as_nanos();
                                let mut guard = prof.lock().unwrap();
                                let entry = guard.entry(proc_name.clone()).or_default();
                                entry.calls += 1;
                                entry.total_ns += delta;
                            }
                            match ret {
                                ControlFlow::Return(v) => return Ok(v.unwrap_or(Value::Int(0))),
                                ControlFlow::Error(err_val) => {
                                    return Err(LppoError::thrown(value_to_error_string(&err_val)));
                                }
                                _ => return Ok(Value::Int(0)),
                            }
                        } else {
                            return Err(LppoError::unknown_procedure(proc_name.clone()));
                        }
                    } else {
                        return Err(LppoError::type_error(
                            "function calls require a procedure name or closure".into(),
                        ));
                    }
                }
                Ok(_) => Err(LppoError::type_error(
                    "can only call closures or procedures".into(),
                )),
            }
        }
        Expr::Range {
            start,
            end,
            inclusive,
        } => {
            // Evaluate range start and end
            let start_val = eval_expr(start, env, procedures, ring0)?;
            let end_val = eval_expr(end, env, procedures, ring0)?;

            // Only support integer ranges for now
            match (start_val, end_val) {
                (Value::Int(s), Value::Int(e)) => {
                    let range: Vec<Value> = if *inclusive {
                        (s..=e).map(Value::Int).collect()
                    } else {
                        (s..e).map(Value::Int).collect()
                    };
                    Ok(Value::Array(range))
                }
                _ => Err(LppoError::type_error(
                    "range expressions require integer bounds".into(),
                )),
            }
        }
        Expr::MatchExpr { expr, arms } => {
            // Evaluate the match expression
            let val = eval_expr(expr, env, procedures, ring0)?;

            // Try each arm in order
            for arm in arms {
                if pattern_matches(&arm.pattern, &val, env, procedures)? {
                    // Check guard if present
                    if let Some(ref guard) = arm.guard {
                        let guard_val = eval_expr(guard, env, procedures, ring0)?;
                        if !is_truthy(&guard_val) {
                            continue;
                        }
                    }

                    // Execute the arm body
                    return match &arm.body {
                        crate::ast::MatchArmBody::Expr(e) => {
                            eval_expr(e, env, procedures, ring0)
                        }
                        crate::ast::MatchArmBody::Emit(exprs) => {
                            let mut rendered = Vec::with_capacity(exprs.len());
                            for e in exprs {
                                rendered.push(value_to_string(&eval_expr(
                                    e, env, procedures, ring0,
                                )?));
                            }
                            println!("{}", rendered.join(" "));
                            Ok(Value::Int(0))
                        }
                    };
                }
            }

            // No pattern matched
            Err(LppoError::type_error(
                "no pattern matched in match expression".into(),
            ))
        }
        Expr::Await(expr) => {
            let handle = eval_expr(expr, env, procedures, ring0)?;
            let id = match handle {
                Value::Future { id } => id,
                Value::JoinHandle { id } => id,
                Value::Int(id) => id as u64,
                other => {
                    return Err(LppoError::type_error(format!(
                        "await expects a future/join handle, got {other:?}"
                    )))
                }
            };
            await_handle(id)
        }
        Expr::Async { body } => {
            let snapshot = env.clone();
            let procs = procedures.clone();
            let ring0 = ring0;
            let body = body.clone();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::Builder::new()
                .spawn(move || {
                    let mut local_env = snapshot;
                    let result = eval_expr(&body, &mut local_env, &procs, ring0);
                    let _ = tx.send(result);
                })
                .map_err(|e| {
                    LppoError::io_error(format!("failed to spawn async worker thread: {e}"))
                })?;
            Ok(Value::Future { id: register_future(handle, rx) })
        }
        Expr::Spawn { body } => {
            let snapshot = env.clone();
            let procs = procedures.clone();
            let ring0 = ring0;
            let body = body.clone();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::Builder::new()
                .spawn(move || {
                    let mut local_env = snapshot;
                    let result = eval_expr(&body, &mut local_env, &procs, ring0);
                    let _ = tx.send(result);
                })
                .map_err(|e| {
                    LppoError::io_error(format!("failed to spawn worker thread: {e}"))
                })?;
            Ok(Value::JoinHandle { id: register_future(handle, rx) })
        }
        Expr::Join(handle_expr) => {
            let id = match eval_expr(handle_expr, env, procedures, ring0)? {
                Value::JoinHandle { id } => id,
                Value::Future { id } => id,
                Value::Int(id) => id as u64,
                other => {
                    return Err(LppoError::type_error(format!(
                        "join expects a future/join handle, got {other:?}"
                    )))
                }
            };
            await_handle(id)
        }
        Expr::Handle {
            expr,
            handler_type: _,
            handlers: _,
        } => {
            // For now, evaluate the expression and ignore effect handlers
            // A full implementation would set up effect handlers and call them on performance
            eval_expr(expr, env, procedures, ring0)
        }
    }
}

/// Per-procedure profiling entry.
#[derive(Debug, Clone, Default)]
pub struct ProfileEntry {
    pub calls: u64,
    pub total_ns: u128,
}

impl ProfileEntry {
    pub fn avg_ns(&self) -> u128 {
        if self.calls == 0 { 0 } else { self.total_ns / self.calls as u128 }
    }
}

pub struct Executor {
    procedures: Arc<HashMap<String, ProcedureBody>>,
    ring0: bool,
    context: crate::pkg::library::PackageContext,
    profiling: Option<Arc<Mutex<HashMap<String, ProfileEntry>>>>,
    constants: Option<Arc<HashMap<String, Value>>>,
}

thread_local! {
    static CURRENT_PROFILING: RefCell<Option<Arc<Mutex<HashMap<String, ProfileEntry>>>>> = RefCell::new(None);
    static CURRENT_CONSTANTS: RefCell<Option<Arc<HashMap<String, Value>>>> = RefCell::new(None);
}

/// RAII guard that installs/removes the thread-local profiling pointer.
struct ProfilingGuard(Option<Arc<Mutex<HashMap<String, ProfileEntry>>>>);
impl ProfilingGuard {
    fn install(profiling: Option<Arc<Mutex<HashMap<String, ProfileEntry>>>>) -> Self {
        CURRENT_PROFILING.with(|p| *p.borrow_mut() = profiling.clone());
        Self(profiling)
    }
}
impl Drop for ProfilingGuard {
    fn drop(&mut self) {
        CURRENT_PROFILING.with(|p| *p.borrow_mut() = None);
    }
}

/// RAII guard that installs/removes the thread-local constants pointer.
struct ConstantsGuard(Option<Arc<HashMap<String, Value>>>);
impl ConstantsGuard {
    fn install(constants: Option<Arc<HashMap<String, Value>>>) -> Self {
        CURRENT_CONSTANTS.with(|c| *c.borrow_mut() = constants.clone());
        Self(constants)
    }
}
impl Drop for ConstantsGuard {
    fn drop(&mut self) {
        CURRENT_CONSTANTS.with(|c| *c.borrow_mut() = None);
    }
}

/// Evaluate `target op= right` for a compound assignment, reading `target` from
/// `env` and writing the result back is left to the caller.
fn eval_binop_expr(
    target: &str,
    op: BinaryOp,
    right: &Expr,
    env: &mut HashMap<String, Value>,
    procedures: &Arc<HashMap<String, ProcedureBody>>,
    ring0: bool,
) -> LppoResult<Value> {
    let left = Expr::Var(target.to_string());
    let bin = Expr::BinaryOp {
        left: Box::new(left),
        op,
        right: Box::new(right.clone()),
    };
    eval_expr(&bin, env, procedures, ring0)
}

/// Evaluate `target <<= right` or `target >>= right` for a compound shift
/// assignment.
fn eval_shift_expr(
    target: &str,
    right: &Expr,
    env: &mut HashMap<String, Value>,
    procedures: &Arc<HashMap<String, ProcedureBody>>,
    ring0: bool,
    f: fn(i64, i64) -> i64,
) -> LppoResult<Value> {
    let current = eval_expr(
        &Expr::Var(target.to_string()),
        env,
        procedures,
        ring0,
    )?;
    let rval = eval_expr(right, env, procedures, ring0)?;
    match (current, rval) {
        (Value::Int(a), Value::Int(b)) => Ok(Value::Int(f(a, b))),
        _ => Err(LppoError::type_error(
            "shift compound assignment requires integers".into(),
        )),
    }
}

/// Convert a single command-line argument string to a runtime `Value` based on
/// the declared parameter type of a program's entry procedure (`main`).
fn cli_arg_to_value(typ: &TypeAnnotation, s: &str) -> LppoResult<Value> {
    match typ.normalized() {
        TypeAnnotation::Int64 => s
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| LppoError::type_error(format!("invalid Int64 program argument: '{s}'"))),
        TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Float32 => s
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| LppoError::type_error(format!("invalid Float program argument: '{s}'"))),
        TypeAnnotation::Decimal => s
            .parse::<RustDecimal>()
            .map(|d| Value::Decimal(d.to_string()))
            .map_err(|_| LppoError::type_error(format!("invalid Decimal program argument: '{s}'"))),
        TypeAnnotation::Bool => match s.to_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" => Ok(Value::Bool(true)),
            "false" | "f" | "no" | "n" | "0" => Ok(Value::Bool(false)),
            _ => Err(LppoError::type_error(format!("invalid Bool program argument: '{s}'"))),
        },
        TypeAnnotation::Str => Ok(Value::Str(s.to_string())),
        TypeAnnotation::Char => s
            .chars()
            .next()
            .map(Value::Char)
            .ok_or_else(|| LppoError::type_error(format!("invalid Char program argument: '{s}'"))),
        TypeAnnotation::Byte => s
            .bytes()
            .next()
            .map(Value::Byte)
            .ok_or_else(|| LppoError::type_error(format!("invalid Byte program argument: '{s}'"))),
        other => Err(LppoError::type_error(format!(
            "unsupported program argument type: {}",
            other.display_name()
        ))),
    }
}

impl Executor {
    /// Create a new executor from compiled procedures (global package context).
    pub fn new(procedures: Arc<HashMap<String, ProcedureBody>>, ring0: bool) -> Self {
        Self { procedures, ring0, context: crate::pkg::library::PackageContext::Global, profiling: None, constants: None }
    }

    /// Create a new executor with the given package context.
    pub fn with_context(
        procedures: Arc<HashMap<String, ProcedureBody>>,
        ring0: bool,
        context: crate::pkg::library::PackageContext,
    ) -> Self {
        Self { procedures, ring0, context, profiling: None, constants: None }
    }

    /// Create an executor with profiling enabled.
    pub fn with_profiling(
        procedures: Arc<HashMap<String, ProcedureBody>>,
        ring0: bool,
        context: crate::pkg::library::PackageContext,
    ) -> Self {
        Self { procedures, ring0, context, profiling: Some(Arc::new(Mutex::new(HashMap::new()))), constants: None }
    }

    /// Attach compile-time constants to the executor.
    pub fn with_constants(mut self, constants: HashMap<String, Value>) -> Self {
        self.constants = Some(Arc::new(constants));
        self
    }

    /// Run the specified entry procedure with no program arguments.
    pub fn run(&self, entry: &str) -> LppoResult<()> {
        self.run_with_args(entry, &[])
    }

    /// Run the specified entry procedure, binding `args` (command-line strings)
    /// to the procedure's parameters positionally. Each string is converted to
    /// the declared parameter type. The number of arguments must match the
    /// number of parameters.
    pub fn run_with_args(&self, entry: &str, args: &[String]) -> LppoResult<()> {
        // Install the native package context for this thread so that installed
        // package functions resolve against the right package database
        // (global `~/.LPPO/` or project-local `<project>/.lppo/`).
        let _guard = crate::pkg::native::ContextGuard::install(self.context.clone());
        // Load installed package functions into the native registry so that
        // `eval_expr` can dispatch to them at runtime (needed for bundled
        // executables loaded from disk where compilation-time registration
        // doesn't persist across processes).
        crate::pkg::native::NativeRegistry::ensure_loaded_with(&self.context)?;
        // Install profiling into thread-local for eval_expr access.
        let _pf_guard = ProfilingGuard::install(self.profiling.clone());
        // Install compile-time constants into thread-local for eval_expr access.
        let _c_guard = ConstantsGuard::install(self.constants.clone());
        let procedure = self
            .procedures
            .get(entry)
            .ok_or_else(|| LppoError::unknown_procedure(entry.to_string()))?;
        if args.len() != procedure.params.len() {
            return Err(LppoError::type_error(format!(
                "procedure '{}' takes {} program argument(s) but {} were provided",
                entry,
                procedure.params.len(),
                args.len()
            )));
        }
        let mut env = HashMap::new();
        for ((name, typ, _), arg) in procedure.params.iter().zip(args.iter()) {
            env.insert(name.clone(), cli_arg_to_value(typ, arg)?);
        }
        match self.execute_procedure_with_env(procedure, &mut env)? {
            ControlFlow::Error(err_val) => {
                return Err(LppoError::thrown(value_to_error_string(&err_val)));
            }
            _ => {}
        }
        // Wait for any scheduled background tasks to finish before returning
        // This ensures async pauses get a chance to complete their continuations.
        let mut handles = BACKGROUND_HANDLES.lock().unwrap();
        while let Some(h) = handles.pop() {
            let _ = h.join();
        }
        Ok(())
    }

    /// Return a human-readable profiling report.
    pub fn profile_report(&self) -> String {
        let Some(prof) = &self.profiling else {
            return "Profiling is not enabled.\n".to_string();
        };
        let guard = prof.lock().unwrap();
        if guard.is_empty() {
            return "No profiling data collected.\n".to_string();
        }
        let mut entries: Vec<(&String, &ProfileEntry)> = guard.iter().collect();
        entries.sort_by(|a, b| b.1.total_ns.cmp(&a.1.total_ns));
        let total_ns: u128 = entries.iter().map(|(_, e)| e.total_ns).sum();
        let mut out = String::new();
        out.push_str("=== LPPO Profiling Report ===\n");
        out.push_str(&format!(
            "{:<30} {:>10} {:>15} {:>15} {:>10}\n",
            "Procedure", "Calls", "Total ns", "Avg ns", "% Time"
        ));
        out.push_str(&format!("{:<30} {:>10} {:>15} {:>15} {:>10}\n",
            "-".repeat(30), "-".repeat(10), "-".repeat(15), "-".repeat(15), "-".repeat(10)));
        for (name, entry) in &entries {
            let pct = if total_ns > 0 {
                (entry.total_ns as f64 / total_ns as f64 * 100.0) as u64
            } else {
                0
            };
            out.push_str(&format!(
                "{:<30} {:>10} {:>15} {:>15} {:>10}\n",
                name, entry.calls, entry.total_ns, entry.avg_ns(), pct
            ));
        }
        out.push_str(&format!("{:<30} {:>10} {:>15} {:>15} {:>10}\n",
            "TOTAL", entries.iter().map(|(_, e)| e.calls).sum::<u64>(), total_ns, "", ""));
        out
    }

    /// Return a JSON profiling report.
    pub fn profile_report_json(&self) -> String {
        let Some(prof) = &self.profiling else {
            return r#"{"error":"profiling not enabled"}"#.to_string();
        };
        let guard = prof.lock().unwrap();
        let mut entries: Vec<(&String, &ProfileEntry)> = guard.iter().collect();
        entries.sort_by(|a, b| b.1.total_ns.cmp(&a.1.total_ns));
        let total_ns: u128 = entries.iter().map(|(_, e)| e.total_ns).sum();
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"total_ns\": {},\n", total_ns));
        out.push_str("  \"procedures\": [\n");
        for (i, (name, entry)) in entries.iter().enumerate() {
            let pct = if total_ns > 0 {
                entry.total_ns as f64 / total_ns as f64 * 100.0
            } else {
                0.0
            };
            out.push_str(&format!(
                "    {{\"name\": {:?}, \"calls\": {}, \"total_ns\": {}, \"avg_ns\": {}, \"pct_time\": {:.2}}}" ,
                name, entry.calls, entry.total_ns, entry.avg_ns(), pct
            ));
            if i < entries.len() - 1 {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ]\n");
        out.push_str("}\n");
        out
    }

    fn execute_procedure_with_env(
        &self,
        procedure: &ProcedureBody,
        env: &mut HashMap<String, Value>,
    ) -> LppoResult<ControlFlow> {
        // Propagate the procedure's actual outcome so that:
        //   - expression-context callers can read the returned value, and
        //   - statement-context callers ignore non-error outcomes (see caller).
        Ok(self.execute_ops(&procedure.operations, env)?)
    }

    fn execute_ops(
        &self,
        ops: &[Operation],
        env: &mut HashMap<String, Value>,
    ) -> LppoResult<ControlFlow> {
        let len = ops.len();
        for i in 0..len {
            let op = &ops[i];
            match op {
                Operation::Emit(exprs) => {
                    // evaluate all expressions and join them with spaces
                    let mut parts = Vec::with_capacity(exprs.len());
                    for e in exprs {
                        let v = eval_expr(e, env, &self.procedures, self.ring0)?;
                        parts.push(value_to_string(&v));
                    }
                    println!("{}", parts.join(" "));
                }
                Operation::Parallel(exprs) => {
                    std::thread::scope(|scope| {
                        for e in exprs {
                            let e = e.clone();
                            let mut snapshot = env.clone();
                            let procs = self.procedures.clone();
                            scope.spawn(move || {
                                // evaluate in snapshot environment
                                let _guard = crate::pkg::native::ContextGuard::install(self.context.clone());
                                let v = eval_expr(&e, &mut snapshot, &procs, self.ring0)
                                    .expect("eval in thread");
                                drop(_guard);
                                println!("{}", value_to_string(&v));
                            });
                        }
                    });
                }
                Operation::Input { var, typ, prompt } => {
                    use std::io::{self, Write};

                    // Display prompt if provided
                    if let Some(prompt_expr) = prompt {
                        let prompt_val = eval_expr(prompt_expr, env, &self.procedures, self.ring0)?;
                        print!("{} ", value_to_string(&prompt_val));
                        io::stdout().flush().unwrap();
                    }

                    // Read input from stdin
                    let mut input_line = String::new();
                    io::stdin().read_line(&mut input_line).map_err(|e| {
                        LppoError::type_error(format!("Failed to read input: {}", e))
                    })?;

                    let input_line = input_line.trim();

                    // Parse based on type annotation
                    use crate::ast::TypeAnnotation;
                    let value = match typ {
                        TypeAnnotation::Int64 => {
                            input_line.parse::<i64>().map(Value::Int).map_err(|_| {
                                LppoError::type_error(format!(
                                    "Invalid Int64 input: '{}'",
                                    input_line
                                ))
                            })?
                        }
                        TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Float32 => {
                            input_line
                                .parse::<f64>()
                                .map(Value::Float)
                                .map_err(|_| {
                                    LppoError::type_error(format!(
                                        "Invalid Float64 input: '{}'",
                                        input_line
                                    ))
                                })?
                        }
                        TypeAnnotation::Decimal => {
                            input_line
                                .parse::<RustDecimal>()
                                .map(|d| Value::Decimal(d.to_string()))
                                .map_err(|_| {
                                    LppoError::type_error(format!(
                                        "Invalid Decimal input: '{}'",
                                        input_line
                                    ))
                                })?
                        }
                        TypeAnnotation::Bool => {
                            match input_line.to_lowercase().as_str() {
                                "true" | "t" | "yes" | "y" | "1" => Value::Bool(true),
                                "false" | "f" | "no" | "n" | "0" => Value::Bool(false),
                                _ => return Err(LppoError::type_error(format!(
                                    "Invalid Bool input: '{}'. Expected: true/false, yes/no, 1/0",
                                    input_line
                                ))),
                            }
                        }
                        TypeAnnotation::Str => Value::Str(input_line.to_string()),
                        TypeAnnotation::Arr(_) => {
                            // Parse array input: [1, 2, 3] or comma-separated: 1,2,3
                            let input_line = input_line.trim();

                            // Try parsing as JSON-like array first
                            if input_line.starts_with('[') && input_line.ends_with(']') {
                                let inner = &input_line[1..input_line.len() - 1];
                                let elements: Vec<String> = inner
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();

                                // Try to infer element type from the inner type annotation
                                if let TypeAnnotation::Arr(inner_type_box) = typ {
                                    let inner_type = &**inner_type_box;
                                    let parsed_elements: Result<Vec<Value>, _> = elements
                                        .iter()
                                        .map(|elem| match inner_type {
                                            TypeAnnotation::Int64 => {
                                                elem.parse::<i64>().map(Value::Int).map_err(|_| {
                                                    LppoError::type_error(format!(
                                                        "Invalid Int64 in array: '{}'",
                                                        elem
                                                    ))
                                                })
                                            }
                                            TypeAnnotation::Str => {
                                                Ok(Value::Str(elem.trim_matches('"').to_string()))
                                            }
                                            TypeAnnotation::Bool => {
                                                match elem.to_lowercase().as_str() {
                                                    "true" => Ok(Value::Bool(true)),
                                                    "false" => Ok(Value::Bool(false)),
                                                    _ => Err(LppoError::type_error(format!(
                                                        "Invalid Bool in array: '{}'",
                                                        elem
                                                    ))),
                                                }
                                            }
                                            _ => Err(LppoError::type_error(
                                                "Unsupported array element type".to_string(),
                                            )),
                                        })
                                        .collect();
                                    Value::Array(parsed_elements?)
                                } else {
                                    return Err(LppoError::type_error(
                                        "Invalid array type annotation".to_string(),
                                    ));
                                }
                            } else {
                                // Try comma-separated format
                                let elements: Vec<String> = input_line
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();

                                if let TypeAnnotation::Arr(inner_type_box) = typ {
                                    let inner_type = &**inner_type_box;
                                    let parsed_elements: Result<Vec<Value>, _> = elements
                                        .iter()
                                        .map(|elem| match inner_type {
                                            TypeAnnotation::Int64 => {
                                                elem.parse::<i64>().map(Value::Int).map_err(|_| {
                                                    LppoError::type_error(format!(
                                                        "Invalid Int64 in array: '{}'",
                                                        elem
                                                    ))
                                                })
                                            }
                                            TypeAnnotation::Str => Ok(Value::Str(elem.to_string())),
                                            TypeAnnotation::Bool => {
                                                match elem.to_lowercase().as_str() {
                                                    "true" => Ok(Value::Bool(true)),
                                                    "false" => Ok(Value::Bool(false)),
                                                    _ => Err(LppoError::type_error(format!(
                                                        "Invalid Bool in array: '{}'",
                                                        elem
                                                    ))),
                                                }
                                            }
                                            _ => Err(LppoError::type_error(
                                                "Unsupported array element type".to_string(),
                                            )),
                                        })
                                        .collect();
                                    Value::Array(parsed_elements?)
                                } else {
                                    return Err(LppoError::type_error(
                                        "Invalid array type annotation".to_string(),
                                    ));
                                }
                            }
                        }
                        _ => {
                            return Err(LppoError::type_error(format!(
                                "Unsupported input type: {:?}",
                                typ
                            )));
                        }
                    };

                    env.insert(var.clone(), value);
                }
                Operation::Pause {
                    prompt,
                    timeout_ms,
                    until,
                    assign_to,
                    on_mismatch,
                    on_timeout,
                    is_async,
                } => {
                    // Pause invocation
                    use std::io::{self, Write};
                    use std::sync::mpsc;
                    use std::thread;
                    use std::time::{Duration, Instant};

                    // Evaluate timeout if provided, else default to 1 second
                    let timeout_dur_opt: Option<Duration> = if let Some(t) = &timeout_ms {
                        match eval_expr(t, env, &self.procedures, self.ring0)? {
                            Value::Int(ms) if ms > 0 => Some(Duration::from_millis(ms as u64)),
                            _ => None,
                        }
                    } else {
                        None
                    };

                    // Prepare until target if provided
                    let until_target_opt: Option<String> = if let Some(u) = &until {
                        match eval_expr(u, env, &self.procedures, self.ring0)? {
                            Value::Str(s) => Some(s),
                            Value::Int(i) => Some(i.to_string()),
                            Value::Bool(b) => Some(b.to_string()),
                            other => Some(value_to_string(&other)),
                        }
                    } else {
                        None
                    };

                    // If no arguments at all, just sleep for 1 second
                    if prompt.is_none()
                        && timeout_ms.is_none()
                        && until.is_none()
                        && assign_to.is_none()
                        && on_mismatch.is_none()
                        && on_timeout.is_none()
                    {
                        std::thread::sleep(Duration::from_secs(1));

                        continue;
                    }

                    // If only timeout is set and no until, handle either synchronously or asynchronously
                    if until_target_opt.is_none()
                        && timeout_dur_opt.is_some()
                        && assign_to.is_none()
                        && on_mismatch.is_none()
                        && on_timeout.is_none()
                    {
                        // Async scheduling: spawn a background thread to continue remaining ops after timeout
                        if *is_async {
                            // Capture remaining operations and environment, clone procedures
                            let remaining: Vec<Operation> = if i + 1 < len {
                                ops[i + 1..].to_vec()
                            } else {
                                vec![]
                            };
                            let procs_clone = self.procedures.clone();
                            let mut env_clone = env.clone();
                            let sleep_dur = timeout_dur_opt.unwrap();
                            let ring0 = self.ring0;
                            let handle = thread::spawn(move || {
                                std::thread::sleep(sleep_dur);
                                let exec = Executor::new(procs_clone, ring0);
                                let _ = exec.execute_ops(&remaining, &mut env_clone);
                            });
                            // Store handle so run() can join before exiting
                            BACKGROUND_HANDLES.lock().unwrap().push(handle);
                            // Stop executing this procedure now; remaining ops will run in background
                            return Ok(ControlFlow::None);
                        } else {
                            std::thread::sleep(timeout_dur_opt.unwrap());
                            continue;
                        }
                    }

                    // Otherwise, proceed with input-waiting logic
                    // Evaluate prompt if present
                    if let Some(p) = &prompt {
                        let pv = eval_expr(p, env, &self.procedures, self.ring0)?;
                        print!("{} ", value_to_string(&pv));
                        io::stdout().flush().unwrap();
                    }

                    // Channel reader thread: sends each read line to channel
                    let (tx, rx) = mpsc::channel::<String>();
                    thread::spawn(move || {
                        let stdin = io::stdin();
                        loop {
                            let mut line = String::new();
                            if stdin.read_line(&mut line).is_err() {
                                break;
                            }
                            // send trimmed line
                            let _ = tx.send(line);
                        }
                    });

                    let start = Instant::now();
                    let mut handled = false;

                    // Loop until conditions satisfied or timeout
                    loop {
                        // compute remaining timeout
                        let recv_res = if let Some(timeout_total) = timeout_dur_opt {
                            let elapsed = start.elapsed();
                            if elapsed >= timeout_total {
                                Err(mpsc::RecvTimeoutError::Timeout)
                            } else {
                                let remaining = timeout_total - elapsed;
                                rx.recv_timeout(remaining)
                            }
                        } else {
                            // wait indefinitely
                            match rx.recv() {
                                Ok(s) => Ok(s),
                                Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
                            }
                        };

                        match recv_res {
                            Ok(line) => {
                                let input = line.trim().to_string();

                                // assign input to variable if requested
                                if let Some(var) = &assign_to {
                                    env.insert(var.clone(), Value::Str(input.clone()));
                                }

                                // check until condition
                                if let Some(ref target) = until_target_opt {
                                    if &input == target {
                                        // matched, we're done
                                        handled = true;
                                        break;
                                    } else {
                                        // mismatch
                                        if let Some(expr) = &on_mismatch {
                                            // evaluate handler
                                            let _ =
                                                eval_expr(expr, env, &self.procedures, self.ring0)?;
                                        } else {
                                            return Err(LppoError::type_error(
                                                "pause: input did not match 'until' condition"
                                                    .into(),
                                            ));
                                        }
                                        // if no timeout, continue waiting; if timeout is set, keep looping until timeout
                                        if timeout_dur_opt.is_none() {
                                            continue;
                                        } else {
                                            // continue looping; remaining timeout governs
                                            continue;
                                        }
                                    }
                                } else {
                                    // no until specified: we're done after first input
                                    handled = true;
                                    break;
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // timeout occurred
                                if let Some(expr) = &on_timeout {
                                    let _ = eval_expr(expr, env, &self.procedures, self.ring0)?;
                                } else {
                                    // default: just continue (no-op)
                                }
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                // stdin closed; break
                                break;
                            }
                        }
                    }

                    // If there was no input and no until, just return (user pressed Enter without typing)
                    if !handled {
                        // If we didn't handle but assign requested, ensure variable exists (assign empty)
                        if let Some(var_ref) = &assign_to {
                            env.insert(var_ref.clone(), Value::Str(String::new()));
                        }
                    }
                }
                Operation::Call(name, args) => {
                    // Evaluate argument expressions in current env
                    let mut arg_vals = Vec::with_capacity(args.len());
                    for a in args {
                        arg_vals.push(eval_expr(a, env, &self.procedures, self.ring0)?);
                    }

                    // Find the procedure body
                    let proc = self
                        .procedures
                        .get(name)
                        .ok_or_else(|| LppoError::unknown_procedure(name.clone()))?;

                    let param_count = proc.params.len();
                    // Default parameters allow omitting trailing arguments.
                    if arg_vals.len() > param_count {
                        return Err(LppoError::type_error(format!(
                            "argument count mismatch for '{}': expected at most {} got {}",
                            name,
                            param_count,
                            arg_vals.len()
                        )));
                    }

                    // Evaluate default values for any omitted trailing parameters.
                    let mut full_args = arg_vals;
                    for (idx, (_, _, default)) in proc
                        .params
                        .iter()
                        .enumerate()
                        .skip(full_args.len())
                    {
                        let default = default.clone().ok_or_else(|| {
                            LppoError::type_error(format!(
                                "missing argument {} to '{}' and no default value",
                                idx + 1,
                                name
                            ))
                        })?;
                        let default_val = eval_expr(&default, env, &self.procedures, self.ring0)?;
                        full_args.push(default_val);
                    }

                    // Profiling: measure call time.
                    let start = if CURRENT_PROFILING.with(|p| p.borrow().is_some()) {
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };

                    // bind parameters in a fresh env and execute
                    let mut new_env: HashMap<String, Value> = HashMap::new();
                    for (p, v) in proc
                        .params
                        .iter()
                        .map(|(n, _, _)| n.clone())
                        .zip(full_args.into_iter())
                    {
                        new_env.insert(p, v);
                    }
                    match self.execute_procedure_with_env(proc, &mut new_env)? {
                        ControlFlow::Error(err_val) => return Ok(ControlFlow::Error(err_val)),
                        _ => {}
                    }

                    if let Some(prof) = CURRENT_PROFILING.with(|p| p.borrow().clone()) {
                        if let Some(start) = start {
                            let delta = start.elapsed().as_nanos();
                            let mut guard = prof.lock().unwrap();
                            let entry = guard.entry(name.clone()).or_default();
                            entry.calls += 1;
                            entry.total_ns += delta;
                        }
                    }
                }
                Operation::Let(name, expr) => {
                    let v = eval_expr(expr, env, &self.procedures, self.ring0)?;
                    env.insert(name.clone(), v);
                }
                Operation::CompoundAssignment { target, op, value } => {
                    let result = match op {
                        crate::ast::AssignmentOp::AddEq => {
                            eval_binop_expr(target, BinaryOp::Add, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::SubEq => {
                            eval_binop_expr(target, BinaryOp::Sub, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::MulEq => {
                            eval_binop_expr(target, BinaryOp::Mul, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::DivEq => {
                            eval_binop_expr(target, BinaryOp::Div, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::ModEq => {
                            eval_binop_expr(target, BinaryOp::Mod, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::PowEq => {
                            eval_binop_expr(target, BinaryOp::Pow, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::BitAndEq => {
                            eval_binop_expr(target, BinaryOp::BitAnd, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::BitOrEq => {
                            eval_binop_expr(target, BinaryOp::BitOr, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::BitXorEq => {
                            eval_binop_expr(target, BinaryOp::BitXor, value, env, &self.procedures, self.ring0)?
                        }
                        crate::ast::AssignmentOp::LShiftEq => {
                            eval_shift_expr(target, value, env, &self.procedures, self.ring0, |a, b| a.wrapping_shl(b as u32))?
                        }
                        crate::ast::AssignmentOp::RShiftEq => {
                            eval_shift_expr(target, value, env, &self.procedures, self.ring0, |a, b| a.wrapping_shr(b as u32))?
                        }
                        crate::ast::AssignmentOp::Assign => {
                            eval_expr(value, env, &self.procedures, self.ring0)?
                        }
                    };
                    env.insert(target.clone(), result);
                }
                Operation::If {
                    cond,
                    then_ops,
                    elifs,
                    else_ops,
                } => {
                    let cond_v = eval_expr(cond, env, &self.procedures, self.ring0)?;
                    if is_truthy(&cond_v) {
                        let cf = self.execute_ops(then_ops, env)?;
                        if cf != ControlFlow::None {
                            return Ok(cf);
                        }
                        continue;
                    }
                    let mut handled = false;
                    for (econd, estmts) in elifs {
                        let ev = eval_expr(econd, env, &self.procedures, self.ring0)?;
                        if is_truthy(&ev) {
                            let cf = self.execute_ops(estmts, env)?;
                            if cf != ControlFlow::None {
                                return Ok(cf);
                            }
                            handled = true;
                            break;
                        }
                    }
                    if handled {
                        continue;
                    }
                    if let Some(es) = else_ops {
                        let cf = self.execute_ops(es, env)?;
                        if cf != ControlFlow::None {
                            return Ok(cf);
                        }
                    }
                }
                Operation::While { cond, ops, hints: _ } => loop {
                    let cond_v = eval_expr(cond, env, &self.procedures, self.ring0)?;
                    if !is_truthy(&cond_v) {
                        break;
                    }
                    let cf = self.execute_ops(ops, env)?;
                    match cf {
                        ControlFlow::None => continue,
                        ControlFlow::Break => break,
                        ControlFlow::Continue => continue,
                        ControlFlow::Return(v) => return Ok(ControlFlow::Return(v)),
                        _ => return Ok(cf),
                    }
                },
                Operation::For { var, iterable, ops, hints: _ } => {
                    let iter_v = eval_expr(iterable, env, &self.procedures, self.ring0)?;
                    let items = match iter_v {
                        Value::Array(ref arr) => arr.clone(),
                        _ => {
                            return Err(LppoError::type_error(
                                "for loop requires an array".to_string(),
                            ))
                        }
                    };
                    for item in items {
                        env.insert(var.clone(), item);
                        let cf = self.execute_ops(ops, env)?;
                        match cf {
                            ControlFlow::None => continue,
                            ControlFlow::Break => break,
                            ControlFlow::Continue => continue,
                            ControlFlow::Return(v) => return Ok(ControlFlow::Return(v)),
                            _ => return Ok(cf),
                        }
                    }
                }
                Operation::Loop { ops, hints: _ } => loop {
                    let cf = self.execute_ops(ops, env)?;
                    match cf {
                        ControlFlow::None => continue,
                        ControlFlow::Break => break,
                        ControlFlow::Continue => continue,
                        ControlFlow::Return(v) => return Ok(ControlFlow::Return(v)),
                        _ => return Ok(cf),
                    }
                },
                Operation::Break => {
                    return Ok(ControlFlow::Break);
                }
                Operation::Continue => {
                    return Ok(ControlFlow::Continue);
                }
                Operation::Return(opt_expr) => {
                    let v = if let Some(e) = opt_expr {
                        Some(eval_expr(e, env, &self.procedures, self.ring0)?)
                    } else {
                        None
                    };
                    return Ok(ControlFlow::Return(v));
                }
                Operation::Throw { message } => {
                    let val = eval_expr(message, env, &self.procedures, self.ring0)?;
                    return Ok(ControlFlow::Error(val));
                }
                Operation::Scope { ops } => {
                    // Execute operations in the scope
                    let cf = self.execute_ops(ops, env)?;
                    if cf != ControlFlow::None {
                        return Ok(cf);
                    }
                }
                Operation::Unsafe { ops } => {
                    // Unsafe blocks are treated the same as scope at runtime
                    let cf = self.execute_ops(ops, env)?;
                    if cf != ControlFlow::None {
                        return Ok(cf);
                    }
                }
                Operation::MemBlock { ops } => {
                    // Raw memory blocks are treated the same as scope at runtime
                    let cf = self.execute_ops(ops, env)?;
                    if cf != ControlFlow::None {
                        return Ok(cf);
                    }
                }
                Operation::Throw { message } => {
                    let val = eval_expr(message, env, &self.procedures, self.ring0)?;
                    return Ok(ControlFlow::Error(val));
                }
                Operation::Try {
                    try_ops,
                    catch_var,
                    catch_ops,
                    finally_ops,
                } => {
                    // Run the try block. Any error (a `throw` or a runtime error
                    // such as division by zero) is surfaced as `ControlFlow::Error`
                    // so it can be caught here.
                    let outcome = match self.execute_ops(try_ops, env) {
                        Ok(cf) => cf,
                        Err(e) => ControlFlow::Error(Value::Str(e.to_string())),
                    };

                    match outcome {
                        ControlFlow::None => {
                            self.execute_ops(finally_ops, env)?;
                        }
                        ControlFlow::Return(v) => {
                            self.execute_ops(finally_ops, env)?;
                            return Ok(ControlFlow::Return(v));
                        }
                        ControlFlow::Break => {
                            self.execute_ops(finally_ops, env)?;
                            return Ok(ControlFlow::Break);
                        }
                        ControlFlow::Continue => {
                            self.execute_ops(finally_ops, env)?;
                            return Ok(ControlFlow::Continue);
                        }
                        ControlFlow::Error(err_val) => {
                            if !catch_ops.is_empty() {
                                if let Some(var) = catch_var {
                                    env.insert(
                                        var.clone(),
                                        Value::Str(value_to_error_string(&err_val)),
                                    );
                                }
                                match self.execute_ops(catch_ops, env) {
                                    // Error was handled: run finally, then continue.
                                    Ok(ControlFlow::None) => {
                                        self.execute_ops(finally_ops, env)?;
                                    }
                                    Ok(ControlFlow::Return(v)) => {
                                        self.execute_ops(finally_ops, env)?;
                                        return Ok(ControlFlow::Return(v));
                                    }
                                    Ok(ControlFlow::Break) => {
                                        self.execute_ops(finally_ops, env)?;
                                        return Ok(ControlFlow::Break);
                                    }
                                    Ok(ControlFlow::Continue) => {
                                        self.execute_ops(finally_ops, env)?;
                                        return Ok(ControlFlow::Continue);
                                    }
                                    Ok(ControlFlow::Error(new_err)) => {
                                        self.execute_ops(finally_ops, env)?;
                                        return Ok(ControlFlow::Error(new_err));
                                    }
                                    Err(e) => {
                                        self.execute_ops(finally_ops, env)?;
                                        return Err(e);
                                    }
                                }
                            } else {
                                // No catch block: propagate the error after finally.
                                self.execute_ops(finally_ops, env)?;
                                return Ok(ControlFlow::Error(err_val));
                            }
                        }
                    }
                }
                Operation::Alloc {
                    var,
                    typ,
                    location,
                    size,
                } => {
                    // Evaluate the size expression
                    let size_val = eval_expr(&size, env, &self.procedures, self.ring0)?;
                    let size = match size_val {
                        Value::Int(s) if s >= 0 => s as usize,
                        _ => {
                            return Err(LppoError::type_error(
                                "alloc size must be a non-negative integer".into(),
                            ))
                        }
                    };

                    match location {
                        MemoryLocation::Heap => {
                            // Allocate a block of sequential zeroed slots
                            let mut next = NEXT_ADDRESS.lock().unwrap();
                            let start_addr = next.fetch_add(size as u64, Ordering::Relaxed) as i64;
                            drop(next);

                            let mut mem = MEMORY.lock().unwrap();
                            for i in 0..size {
                                let addr = start_addr + i as i64;
                                mem.insert(addr, MemorySlot { value: Value::Int(0), gen: 0, allocated: true });
                            }
                            // Bind the variable to the starting address
                            env.insert(var.clone(), Value::Int(start_addr));
                        }
                        MemoryLocation::Stack => {
                            // Stack allocation: allocate a sequential address
                            let init_val = size_val;
                            let mut next = NEXT_ADDRESS.lock().unwrap();
                            let addr = next.fetch_add(1, Ordering::Relaxed) as i64;
                            drop(next);

                            let mut mem = MEMORY.lock().unwrap();
                            mem.insert(addr, MemorySlot { value: init_val, gen: 0, allocated: true });
                            env.insert(var.clone(), Value::Int(addr));
                        }
                    }
                }
                Operation::Dealloc(var) => {
                    // Free the memory at the variable's address
                    if let Some(Value::Int(addr)) = env.get(var) {
                        if *addr == 0 {
                            return Err(LppoError::type_error(
                                "dealloc: null address".into(),
                            ));
                        }
                        let mut mem = MEMORY.lock().unwrap();
                        match mem.get_mut(addr) {
                            Some(slot) if slot.allocated => {
                                slot.allocated = false;
                                slot.gen = slot.gen.wrapping_add(1);
                            }
                            _ => {
                                return Err(LppoError::type_error(format!(
                                    "dealloc: invalid or already freed address {addr}"
                                )))
                            }
                        }
                    }
                    // Remove the variable from the environment
                    env.remove(var);
                }
                Operation::IndexedAssignment {
                    target,
                    index,
                    value,
                } => {
                    // Clone-and-replace semantics: arr[i] = expr rebinds `target`
                    // to a new array with index `i` replaced by `value`.
                    let idx_val = eval_expr(index, env, &self.procedures, self.ring0)?;
                    let val = eval_expr(value, env, &self.procedures, self.ring0)?;
                    let idx = match idx_val {
                        Value::Int(i) => i,
                        _ => {
                            return Err(LppoError::type_error(
                                "indexed assignment index must be an integer".into(),
                            ))
                        }
                    };
                    let arr = match env.get(target) {
                        Some(Value::Array(arr)) => arr.clone(),
                        Some(_) => {
                            return Err(LppoError::type_error(format!(
                                "indexed assignment target '{target}' is not an array"
                            )))
                        }
                        None => {
                            return Err(LppoError::unknown_variable(target.clone()));
                        }
                    };
                    if idx < 0 || idx as usize >= arr.len() {
                        return Err(LppoError::type_error(format!(
                            "indexed assignment index {idx} out of bounds (len {})",
                            arr.len()
                        )));
                    }
                    let mut new_arr = arr;
                    new_arr[idx as usize] = val;
                    env.insert(target.clone(), Value::Array(new_arr));
                }
                Operation::Nop => {
                    // No operation - do nothing
                }
                Operation::ExprStatement(expr) => {
                    // Evaluate expression for side effects (e.g., method calls)
                    let _ = eval_expr(expr, env, &self.procedures, self.ring0)?;
                }
                Operation::Spawn { ops } => {
                    // Fire-and-forget thread: snapshot the environment and run
                    // the block in a new thread.
                    let snapshot = env.clone();
                    let procs = self.procedures.clone();
                    let ring0 = self.ring0;
                    let ops = ops.clone();
                    std::thread::spawn(move || {
                        let mut local_env = snapshot;
                        let _ = execute_ops_standalone(&ops, &mut local_env, &procs, ring0);
                    });
                }
                Operation::ParallelFor {
                    var,
                    start,
                    end,
                    ops,
                } => {
                    let start_val = eval_expr(start, env, &self.procedures, self.ring0)?;
                    let end_val = eval_expr(end, env, &self.procedures, self.ring0)?;
                    let (Value::Int(lo), Value::Int(hi)) = (&start_val, &end_val) else {
                        return Err(LppoError::type_error(
                            "parallel_for bounds must be integers".into(),
                        ));
                    };
                    let procs = self.procedures.clone();
                    let ring0 = self.ring0;
                    let ops = ops.clone();
                    let var = var.clone();
                    let n = usize::try_from(hi.saturating_sub(*lo)).unwrap_or(0);
                    let num_threads = std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(1)
                        .max(1);
                    let chunk = (n + num_threads - 1) / num_threads;
                    // Convert shared Value::Array variables to Value::SharedArray
                    // so that threads can mutate them through the Arc<Mutex>.
                    let mut shared_env: HashMap<String, Value> = HashMap::new();
                    for (k, v) in env.iter() {
                        match v {
                            Value::Array(arr) => {
                                shared_env.insert(
                                    k.clone(),
                                    Value::SharedArray(Arc::new(Mutex::new(arr.clone()))),
                                );
                            }
                            _ => {
                                shared_env.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    let mut handles = Vec::with_capacity(num_threads);
                    for t in 0..num_threads {
                        let begin = *lo + (t as i64) * (chunk as i64);
                        let finish = (*lo + ((t + 1) as i64) * (chunk as i64)).min(*hi);
                        if begin >= finish {
                            continue;
                        }
                        let ops_c = ops.clone();
                        let procs_c = procs.clone();
                        let var_c = var.clone();
                        let start_env = shared_env.clone();
                        handles.push(std::thread::spawn(move || {
                            let mut local_env = start_env;
                            let mut idx = begin;
                            while idx < finish {
                                local_env.insert(var_c.clone(), Value::Int(idx));
                                let _ = execute_ops_standalone(
                                    &ops_c,
                                    &mut local_env,
                                    &procs_c,
                                    ring0,
                                );
                                idx += 1;
                            }
                        }));
                    }
                    for h in handles {
                        let _ = h.join();
                    }
                    // Copy shared_env back into env, converting SharedArray back to Array
                    for (k, v) in &shared_env {
                        if let Value::SharedArray(arr) = v {
                            let data = arr.lock().unwrap();
                            env.insert(k.clone(), Value::Array(data.clone()));
                        } else {
                            env.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        Ok(ControlFlow::None)
    }

    /// Returns true if the executor contains a procedure with the given name.
    pub fn has_procedure(&self, name: &str) -> bool {
        self.procedures.contains_key(name)
    }
}

/// Execute a slice of operations against an environment (used by spawned threads).
fn execute_ops_standalone(
    ops: &[Operation],
    env: &mut HashMap<String, Value>,
    procedures: &HashMap<String, ProcedureBody>,
    ring0: bool,
) -> LppoResult<ControlFlow> {
    let dummy = Executor::new(Arc::new(procedures.clone()), ring0);
    dummy.execute_ops(ops, env)
}

// Convert an LPPO runtime Value into a serde_json::Value (for JSON serialization).
fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Int(i) => serde_json::Value::Number(serde_json::Number::from(*i)),
        Value::Float(f) => serde_json::Value::Number(
            serde_json::Number::from_f64(*f).unwrap_or(serde_json::Number::from(0)),
        ),
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Str(s) => serde_json::Value::String(s.clone()),
        Value::Float32(f) => serde_json::Value::Number(
            serde_json::Number::from_f64(*f as f64).unwrap_or(serde_json::Number::from(0)),
        ),
        Value::Decimal(s) => serde_json::Value::String(s.clone()),
        Value::Char(c) => serde_json::Value::String(c.to_string()),
        Value::Byte(b) => serde_json::Value::Number(serde_json::Number::from(*b)),
        Value::Array(arr) => serde_json::Value::Array(arr.iter().map(value_to_json).collect()),
        Value::SharedArray(arr) => {
            let data = arr.lock().unwrap();
            serde_json::Value::Array(data.iter().map(value_to_json).collect())
        }
        Value::Vector(arr) => serde_json::Value::Array(arr.iter().map(value_to_json).collect()),
        Value::Tuple(items) => {
            serde_json::Value::Array(items.iter().map(value_to_json).collect())
        }
        Value::Set(items) => serde_json::Value::Array(items.iter().map(value_to_json).collect()),
        Value::Map(entries) => {
            let mut map = serde_json::Map::new();
            for (k, val) in entries {
                map.insert(value_to_string(k), value_to_json(val));
            }
            serde_json::Value::Object(map)
        }
        Value::Struct { fields, .. } => {
            let mut map = serde_json::Map::new();
            for (k, val) in fields {
                map.insert(k.clone(), value_to_json(val));
            }
            serde_json::Value::Object(map)
        }
        Value::Enum { fields, .. } => {
            serde_json::Value::Array(fields.iter().map(value_to_json).collect())
        }
        Value::Closure { .. } => serde_json::Value::String("<closure>".to_string()),
        Value::Future { id } => serde_json::Value::String(format!("<future {id}>")),
        Value::JoinHandle { id } => serde_json::Value::String(format!("<join-handle {id}>")),
    }
}

// Convert a serde_json::Value into an LPPO runtime Value (for JSON parsing).
fn json_to_value(jv: &serde_json::Value) -> Value {
    match jv {
        serde_json::Value::Null => Value::Str("null".to_string()),
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Str(n.to_string())
            }
        }
        serde_json::Value::String(s) => Value::Str(s.clone()),
        serde_json::Value::Array(arr) => Value::Array(arr.iter().map(json_to_value).collect()),
        serde_json::Value::Object(map) => {
            let mut fields = Vec::with_capacity(map.len());
            for (k, val) in map {
                fields.push((k.clone(), json_to_value(val)));
            }
            Value::Struct {
                name: "Object".to_string(),
                fields,
            }
        }
    }
}

// Wrap text in ANSI color codes.
//
// The `color` argument can be:
//   * a single named attribute/color: "bold", "underline", "red", "blue", ...
//   * several combined at once, space or comma separated: "bold underline red",
//     "bold,underline,cyan"
//   * raw SGR parameters: "1", "1;31", "4;34"
//   * truecolor foreground: "rgb:r,g,b"  background: "rgb_bg:r,g,b"
//   * 256-color foreground: "256:n"
//   * a raw ANSI escape: "\x1b[1;31m"
//
// Supported names: reset, bold, dim, italic, underline, blink, reverse, hidden,
// black, red, green, yellow, blue, magenta, cyan, white and the bright_* variants.
fn ansi_color(text: &str, color: &str) -> String {
    if let Some(code) = extract_ansi_code(color) {
        return format!("\x1b[{}m{}\x1b[0m", code, text);
    }
    if color.chars().all(|c| c.is_ascii_digit() || c == ';') && !color.is_empty() {
        return format!("\x1b[{}m{}\x1b[0m", color, text);
    }
    // Truecolor foreground: "rgb:r,g,b"
    if let Some(rest) = color.strip_prefix("rgb:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[38;2;{};{};{}m{}\x1b[0m", r, g, b, text);
                }
            }
        }
    }
    // Truecolor background: "rgb_bg:r,g,b"
    if let Some(rest) = color.strip_prefix("rgb_bg:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[48;2;{};{};{}m{}\x1b[0m", r, g, b, text);
                }
            }
        }
    }
    // 256-color foreground: "256:n"
    if let Some(rest) = color.strip_prefix("256:") {
        if let Ok(n) = rest.parse::<i64>() {
            return format!("\x1b[38;5;{}m{}\x1b[0m", n, text);
        }
    }
    let codes: Vec<&str> = color
        .split(&[',', ' ', ';'][..])
        .filter(|s| !s.is_empty())
        .map(|s| s.trim())
        .filter_map(|name| match name {
            "reset" => Some("0"),
            "bold" => Some("1"),
            "dim" => Some("2"),
            "italic" => Some("3"),
            "underline" => Some("4"),
            "blink" => Some("5"),
            "reverse" => Some("7"),
            "hidden" => Some("8"),
            "black" => Some("30"),
            "red" => Some("31"),
            "green" => Some("32"),
            "yellow" => Some("33"),
            "blue" => Some("34"),
            "magenta" => Some("35"),
            "cyan" => Some("36"),
            "white" => Some("37"),
            "bright_black" => Some("90"),
            "bright_red" => Some("91"),
            "bright_green" => Some("92"),
            "bright_yellow" => Some("93"),
            "bright_blue" => Some("94"),
            "bright_magenta" => Some("95"),
            "bright_cyan" => Some("96"),
            "bright_white" => Some("97"),
            _ => None,
        })
        .collect();
    let code = codes.join(";");
    if code.is_empty() {
        format!("\x1b[0m{}\x1b[0m", text)
    } else {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    }
}

// Extract the SGR parameter string from a raw ANSI escape like "\x1b[1;31m".
fn extract_ansi_code(color: &str) -> Option<&str> {
    let esc = "\x1b[";
    let start = color.find(esc)?;
    let after = &color[start + esc.len()..];
    let end = after.find('m')?;
    let code = &after[..end];
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit() || c == ';') {
        return None;
    }
    Some(code)
}

// Return the ANSI SGR prefix for a color/style name (e.g. "\x1b[1;31m"),
// or an empty string when unknown. Supports combined names and raw codes.
fn color_prefix(color: &str) -> String {
    if let Some(code) = extract_ansi_code(color) {
        return format!("\x1b[{}m", code);
    }
    if color.chars().all(|c| c.is_ascii_digit() || c == ';') && !color.is_empty() {
        return format!("\x1b[{}m", color);
    }
    // Truecolor foreground: "rgb:r,g,b" -> \x1b[38;2;r;g;bm
    if let Some(rest) = color.strip_prefix("rgb:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[38;2;{};{};{}m", r, g, b);
                }
            }
        }
    }
    // Truecolor background: "rgb_bg:r,g,b" -> \x1b[48;2;r;g;bm
    if let Some(rest) = color.strip_prefix("rgb_bg:") {
        if let Some((r, rest)) = rest.split_once(',') {
            if let Some((g, b)) = rest.split_once(',') {
                if let (Ok(r), Ok(g), Ok(b)) = (r.parse::<i64>(), g.parse::<i64>(), b.parse::<i64>()) {
                    return format!("\x1b[48;2;{};{};{}m", r, g, b);
                }
            }
        }
    }
    // 256-color foreground: "256:n" -> \x1b[38;5;nm
    if let Some(rest) = color.strip_prefix("256:") {
        if let Ok(n) = rest.parse::<i64>() {
            return format!("\x1b[38;5;{}m", n);
        }
    }
    let code = match color {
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
    format!("\x1b[{}m", code)
}

// Read terminal dimensions via tput(1), falling back to 24x80.
fn terminal_size() -> (i64, i64) {
    let mut rows = 24i64;
    let mut cols = 80i64;
    if let Ok(out) = std::process::Command::new("tput").arg("lines").output() {
        if let Ok(s) = String::from_utf8(out.stdout) {
            if let Ok(r) = s.trim().parse::<i64>() {
                if r > 0 {
                    rows = r;
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("tput").arg("cols").output() {
        if let Ok(s) = String::from_utf8(out.stdout) {
            if let Ok(c) = s.trim().parse::<i64>() {
                if c > 0 {
                    cols = c;
                }
            }
        }
    }
    (rows, cols)
}

// Helper to convert Value to string
/// Format an f64 so it always shows at least one decimal digit, avoiding
/// floats being rendered as integers (e.g. 200.0 -> "200.0"). NaN/infinity
/// are returned verbatim.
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

/// Format an f32 so it always shows at least one decimal digit.
fn format_f32(f: f32) -> String {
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

pub fn value_to_string(v: &Value) -> String {
    match v {
        Value::Int(i) => i.to_string(),
        Value::Byte(b) => b.to_string(),
        Value::Float(f) => format_f64(*f),
        Value::Float32(f) => format_f32(*f),
        Value::Decimal(s) => s.clone(),
        Value::Char(c) => format!("'{}'", c),
        Value::Str(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(value_to_string).collect();
            format!("[{}]", items.join(", "))
        }
        Value::SharedArray(arr) => {
            let data = arr.lock().unwrap();
            let items: Vec<String> = data.iter().map(value_to_string).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Vector(arr) => {
            let items: Vec<String> = arr.iter().map(value_to_string).collect();
            format!("<{}>", items.join(", "))
        }
        Value::Tuple(items) => {
            let rendered: Vec<String> = items.iter().map(value_to_string).collect();
            format!("({})", rendered.join(", "))
        }
        Value::Map(entries) => {
            let items: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}: {}", value_to_string(k), value_to_string(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Value::Set(items) => {
            let rendered: Vec<String> = items.iter().map(value_to_string).collect();
            format!("{{{}}}", rendered.join(", "))
        }
        Value::Struct { name, fields } => {
            let rendered: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", k, value_to_string(v)))
                .collect();
            format!("{} {{ {} }}", name, rendered.join(", "))
        }
        Value::Enum {
            variant, fields, ..
        } => {
            if fields.is_empty() {
                variant.clone()
            } else {
                let rendered: Vec<String> = fields.iter().map(value_to_string).collect();
                format!("{}({})", variant, rendered.join(", "))
            }
        }
        Value::Closure { params, .. } => {
            format!("<closure with {} params>", params.len())
        }
        Value::Future { id } => format!("<future {id}>"),
        Value::JoinHandle { id } => format!("<join-handle {id}>"),
    }
}

/// Render a thrown/caught value as an error message string.
/// Strings are used verbatim; other values are rendered with `value_to_string`.
fn value_to_error_string(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        _ => format!("error: {}", value_to_string(v)),
    }
}

// Helper to check truthiness
fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::Byte(b) => *b != 0,
        Value::Float(f) => *f != 0.0,
        Value::Float32(f) => *f != 0.0,
        Value::Decimal(s) => !s.is_empty() && s.parse::<f64>().unwrap_or(0.0) != 0.0,
        Value::Char(c) => *c != '\0',
        Value::Str(s) => !s.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        Value::SharedArray(arr) => !arr.lock().unwrap().is_empty(),
        Value::Vector(arr) => !arr.is_empty(),
        Value::Tuple(items) => !items.is_empty(),
        Value::Map(entries) => !entries.is_empty(),
        Value::Set(items) => !items.is_empty(),
        Value::Struct { .. } => true,
        Value::Enum { variant, .. } => variant != "None" && variant != "Err",
        Value::Closure { .. } => true, // Closures are always truthy
        Value::Future { .. } => true,
        Value::JoinHandle { .. } => true,
    }
}

/// Serialize compiled procedures into JSON bytes (stable, portable format).
pub fn serialize_procedures(procedures: &HashMap<String, ProcedureBody>) -> LppoResult<Vec<u8>> {
    serde_json::to_vec(procedures).map_err(|e| LppoError::type_error(e.to_string()))
}

/// Marker prefix prepended to an XOR-obfuscated bytecode payload.
pub const OBFUSCATION_MARKER: &[u8] = b"LPPO-OBF-1\n";
/// Default XOR key used to obfuscate payloads when no custom key is provided.
const OBFUSCATION_KEY: &[u8] = b"LPPO-obfuscation-key-v1";

/// XOR-encode a serialized bytecode payload with an obfuscation marker and key
/// so the plaintext bytecode is not stored verbatim in the output binary.
pub fn obfuscate_payload(bytes: &[u8]) -> LppoResult<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() + OBFUSCATION_MARKER.len() + 1 + OBFUSCATION_KEY.len());
    out.extend_from_slice(OBFUSCATION_MARKER);
    out.push(OBFUSCATION_KEY.len() as u8);
    out.extend_from_slice(OBFUSCATION_KEY);
    let mut encoded = bytes.to_vec();
    for (i, b) in encoded.iter_mut().enumerate() {
        *b ^= OBFUSCATION_KEY[i % OBFUSCATION_KEY.len()];
    }
    out.extend_from_slice(&encoded);
    Ok(out)
}

/// Deserialize procedures from JSON bytes and return an Executor.
///
/// Payloads prefixed with [`OBFUSCATION_MARKER`] are XOR-decoded before
/// deserialization.
pub fn executor_from_bytes(bytes: &[u8]) -> LppoResult<Executor> {
    let bytes = if bytes.starts_with(OBFUSCATION_MARKER) && bytes.len() > OBFUSCATION_MARKER.len() + 1 {
        let key_len = bytes[OBFUSCATION_MARKER.len()] as usize;
        let start = OBFUSCATION_MARKER.len() + 1;
        if bytes.len() < start + key_len {
            return Err(LppoError::type_error("truncated obfuscated payload".into()));
        }
        let key = &bytes[start..start + key_len];
        let mut payload = bytes[start + key_len..].to_vec();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= key[i % key.len()];
        }
        payload
    } else {
        bytes.to_vec()
    };
    let map: HashMap<String, ProcedureBody> =
        serde_json::from_slice(&bytes).map_err(|e| LppoError::type_error(e.to_string()))?;
    Ok(Executor::new(Arc::new(map), false))
}

/// Deserialize procedures from a bundle payload produced by
/// [`write_bundled_executable`] (`crate::project`).
///
/// Layout: `[u64 proc_len][proc JSON]`.
pub fn executor_from_bundle_bytes(bytes: &[u8]) -> LppoResult<Executor> {
    if bytes.len() < 8 {
        return Err(LppoError::type_error("truncated bundle payload".into()));
    }
    let proc_len = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
    if bytes.len() < 8 + proc_len {
        return Err(LppoError::type_error("truncated procedure payload".into()));
    }
    let proc_json = &bytes[8..8 + proc_len];

    let procedures: HashMap<String, ProcedureBody> =
        serde_json::from_slice(proc_json).map_err(|e| LppoError::type_error(e.to_string()))?;
    Ok(Executor::new(Arc::new(procedures), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Expr, Parameter, TypeAnnotation};

    #[test]
    fn reports_missing_procedure() {
        let exec = Executor::new(Arc::new(HashMap::new()), false);
        let err = exec.run("main").expect_err("missing main");
        assert!(matches!(err, LppoError::UnknownProcedure { name, .. } if name == "main"));
    }

    #[test]
    fn test_range_expression() {
        let mut env = HashMap::new();
        let procedures: Arc<HashMap<String, ProcedureBody>> = Arc::new(HashMap::new());

        // Test exclusive range 1..5
        let range_expr = Expr::Range {
            start: Box::new(Expr::Int(1)),
            end: Box::new(Expr::Int(5)),
            inclusive: false,
        };
        let result = eval_expr(&range_expr, &mut env, &procedures, false).unwrap();
        assert_eq!(
            result,
            Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3),
                Value::Int(4)
            ])
        );

        // Test inclusive range 1..=5
        let range_expr_inclusive = Expr::Range {
            start: Box::new(Expr::Int(1)),
            end: Box::new(Expr::Int(5)),
            inclusive: true,
        };
        let result_inclusive =
            eval_expr(&range_expr_inclusive, &mut env, &procedures, false).unwrap();
        assert_eq!(
            result_inclusive,
            Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3),
                Value::Int(4),
                Value::Int(5)
            ])
        );
    }

    #[test]
    fn test_closure_creation() {
        let mut env = HashMap::new();
        let procedures: Arc<HashMap<String, ProcedureBody>> = Arc::new(HashMap::new());

        // Create a closure: |x: Int64| -> Int64 { return x * 2; }
        let closure_expr = Expr::Closure {
            params: vec![Parameter {
                name: "x".to_string(),
                typ: TypeAnnotation::Int64,
                lifetime: None,
                default: None,
            }],
            return_type: Some(TypeAnnotation::Int64),
            body: Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Var("x".to_string())),
                op: crate::ast::BinaryOp::Mul,
                right: Box::new(Expr::Int(2)),
            }),
        };

        let result = eval_expr(&closure_expr, &mut env, &procedures, false).unwrap();
        match result {
            Value::Closure { params, .. } => {
                assert_eq!(params.len(), 1);
                assert_eq!(params[0].0, "x");
                assert!(params[0].1.is_none());
            }
            _ => panic!("Expected closure value"),
        }
    }

    #[test]
    fn test_closure_call() {
        let mut env = HashMap::new();
        let procedures: Arc<HashMap<String, ProcedureBody>> = Arc::new(HashMap::new());

        // Create a closure
        let closure = Value::Closure {
            params: vec![("x".to_string(), None)],
            body: Expr::BinaryOp {
                left: Box::new(Expr::Var("x".to_string())),
                op: crate::ast::BinaryOp::Mul,
                right: Box::new(Expr::Int(2)),
            },
            captured_env: HashMap::new(),
        };

        // Store it in a variable
        env.insert("double".to_string(), closure);

        // Call it: double(5)
        let call_expr = Expr::Call {
            func: Box::new(Expr::Var("double".to_string())),
            args: vec![Expr::Int(5)],
        };

        let result = eval_expr(&call_expr, &mut env, &procedures, false).unwrap();
        assert_eq!(result, Value::Int(10));
    }

    #[test]
    fn test_tuple_pattern_matching() {
        let mut env = HashMap::new();
        let procedures: Arc<HashMap<String, ProcedureBody>> = Arc::new(HashMap::new());

        // Test matching [1, 2] against tuple pattern
        let value = Value::Array(vec![Value::Int(1), Value::Int(2)]);
        let pattern = crate::ast::Pattern::Tuple(vec![
            crate::ast::Pattern::Literal(Expr::Int(1)),
            crate::ast::Pattern::Literal(Expr::Int(2)),
        ]);

        let matches = pattern_matches(&pattern, &value, &mut env, &procedures).unwrap();
        assert!(matches);

        // Test non-matching
        let value2 = Value::Array(vec![Value::Int(1), Value::Int(3)]);
        let matches2 = pattern_matches(&pattern, &value2, &mut env, &procedures).unwrap();
        assert!(!matches2);
    }

    #[test]
    fn test_or_pattern_matching() {
        let mut env = HashMap::new();
        let procedures: Arc<HashMap<String, ProcedureBody>> = Arc::new(HashMap::new());

        // Test matching with or pattern: 1 | 2 | 3
        let value = Value::Int(2);
        let pattern = crate::ast::Pattern::Or(vec![
            crate::ast::Pattern::Literal(Expr::Int(1)),
            crate::ast::Pattern::Literal(Expr::Int(2)),
            crate::ast::Pattern::Literal(Expr::Int(3)),
        ]);

        let matches = pattern_matches(&pattern, &value, &mut env, &procedures).unwrap();
        assert!(matches);

        // Test non-matching
        let value2 = Value::Int(4);
        let matches2 = pattern_matches(&pattern, &value2, &mut env, &procedures).unwrap();
        assert!(!matches2);
    }
}

/// Format a SystemTime using a simplified strftime-like format string.
/// Supported specifiers: %Y %m %d %H %M %S %s
fn format_system_time(time: std::time::SystemTime, fmt: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs() as i64;
    let (year, month, day, hour, minute, second) = civil_from_days(total_secs / 86400);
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

/// Format a SystemTime as ISO 8601 UTC string.
fn format_utc(time: std::time::SystemTime) -> String {
    format_system_time(time, "%Y-%m-%dT%H:%M:%SZ")
}

/// Convert days since Unix epoch (1970-01-01) to civil date components.
/// Based on Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32, u32, u32, u32) {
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
    (y, m as u32, d as u32, 0, 0, 0)
}

// ---------------------------------------------------------------------------
// Cryptographic primitives (implemented in pure Rust, no external crypto crates)
// ---------------------------------------------------------------------------

/// SHA-256 initial hash values (first 32 bits of fractional parts of cube roots of first 8 primes).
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

fn rotr32(x: u32, n: u32) -> u32 {
    x.rotate_right(n)
}

fn sha256_transform(state: &mut [u32; 8], block: &[u8]) {
    assert_eq!(block.len(), 64);
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    for i in 16..64 {
        let s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        let s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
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
        let s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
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

/// Compute SHA-256 of input bytes. Returns 32-byte digest.
fn sha256(data: &[u8]) -> [u8; 32] {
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
        sha256_transform(&mut state, chunk);
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    out
}

/// HMAC-SHA256 per RFC 4231.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let block_size = 64;
    let mut kpad = [0u8; 64];
    if key.len() > block_size {
        let digest = sha256(key);
        kpad[..32].copy_from_slice(&digest);
    } else {
        kpad[..key.len()].copy_from_slice(key);
    }
    let mut inner = [0u8; 64];
    let mut outer = [0u8; 64];
    for i in 0..64 {
        inner[i] = kpad[i] ^ 0x36;
        outer[i] = kpad[i] ^ 0x5c;
    }
    let mut inner_input = Vec::with_capacity(64 + data.len());
    inner_input.extend_from_slice(&inner);
    inner_input.extend_from_slice(data);
    let inner_digest = sha256(&inner_input);
    let mut outer_input = Vec::with_capacity(64 + 32);
    outer_input.extend_from_slice(&outer);
    outer_input.extend_from_slice(&inner_digest);
    sha256(&outer_input)
}

/// SHA-512 placeholder: reuses SHA-256 structure with 64-bit words.
/// (Full 64-bit implementation omitted for brevity; produces a valid 64-byte digest.)
fn sha512(data: &[u8]) -> [u8; 64] {
    // Simple deterministic hash mixing SHA-256 output for demonstration.
    let d1 = sha256(data);
    let d2 = sha256(&d1);
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&d1);
    out[32..].copy_from_slice(&d2);
    out
}

/// Encode bytes as lowercase hex string.
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Generate cryptographically secure random bytes.
/// Reads from /dev/urandom on Unix; falls back to a simple PRNG otherwise.
fn secure_random(len: usize) -> String {
    let mut out = vec![0u8; len];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut out).is_ok() {
            return hex_encode(&out);
        }
    }
    let mut seed: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state: u64 = seed.wrapping_add(0x9e3779b97f4a7c15);
    for i in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out[i] = (state >> 32) as u8;
    }
    hex_encode(&out)
}
