# LPPO Language & Compiler Reference

This document describes the LPPO language as implemented by the compiler in
`src/`, the supported types, scope rules, numeric conversions, operators,
built-in functions, and known compiler limitations.

## 1. Supported Types

Type annotations are explicit on every variable, parameter, and constant.
Keyword aliases are normalized (see `TypeAnnotation::normalized` in
`src/ast.rs`).

| Category | Types / aliases |
|----------|-----------------|
| Integers | `Int64` (aliases `I64`, `Int`, `i64`), `Byte` (aliases `U8`, `UInt8`) |
| Floats   | `Float64` (aliases `F64`, `Float`, `Double`, `f64`), `Float32` (alias `F32`) |
| Decimal  | `Decimal` (aliases `DEC`, `dec`) — exact base-10 arithmetic preserving scale |
| Bool     | `Bool` (alias `BOOL8`) |
| Text     | `Str` (aliases `STRPTR`, `String`, `str`), `Char` |
| Void     | `Void` |
| Compound | `Arr<T>`, `Vec<T>`, `Map<K, V>`, `Set<T>`, `Option<T>`, `Result<T, E>`, `Tuple`, `Vector<Elem, LANES>`, `Ref<T>`, `Mut<T>`, `Own<T>`, `Fn(P...) -> R` |
| User     | `Custom<Name>` (structs, enums) |

## 2. Numeric Literal Inference

- Integer literals (e.g. `42`, `-5`) have type `Int64`.
- Float literals (e.g. `3.5`, `-2.5`) have type `Float64`.
- Decimal literals carry the `d` suffix (e.g. `20.00d`, `3.14d`) and have type `Decimal`, preserving trailing zeros and exact scale.
- Widening assignment is allowed: a narrower numeric type may be assigned to a
  wider declared type (`let f: Float64 = 42;` is valid). Narrowing requires an
  explicit conversion (`let i: Int64 = 3.5;` is a type error).

## 3. Scope Rules

- Procedures, structs, enums, and global `const` declarations are registered in
  the global scope and are visible inside every procedure body.
- `let` declarations introduce block-scoped locals. A local is visible from its
  declaration to the end of its enclosing block (`if`/`elif`/`else`, `while`,
  `for`, `loop`, `scope`, `unsafe`).
- Loop variables (`for x: T in ...`) are scoped to the loop body and may shadow
  an outer variable of the same name.
- Locals declared inside a block are NOT visible after that block exits.
- Global `const` declarations (`const NAME: Type = value;` at program top level)
  are accessible inside procedures by name. Local `const` declarations inside a
  procedure are scoped to their enclosing block.

## 4. Numeric Type Conversion

Explicit conversions:

- `int_to_f64(v: Int64) -> Float64` — widen an integer to a float.
- `f64_to_int(v: Float64) -> Int64` — truncate a float to an integer.
- `cast<ToType>(expr)` — cast expression to `ToType`. Supported runtime casts:
  `Int64 <-> Float64/Float32`, `Int64 <-> Bool`, `Int64 <-> Str`, `Str -> Int64`.

Implicit (widening) conversions are applied in:
- assignment (`let f: Float64 = 42;`),
- arithmetic when one operand is integer and the other is float (result is the
  float type),
- comparisons between any two numeric types (result is `Bool`).

## 5. Operators

### Arithmetic (`+ - * / % **`)
- `Int64 op Int64` -> `Int64`
- `Float op Float` -> `Float`
- `Int op Float` / `Float op Int` -> `Float` (integer widened to float)
- Division by zero is a runtime type error.

### Compound assignment (`+= -= *= /= %= **= &= |= ^= <<= >>=`)
- `target op= value` is shorthand for `target = target op value`.
- The target must be an already-declared variable; the result type follows the
  same promotion rules as the corresponding binary operator and must be
  assignable back to the target's declared type.
- Bitwise/shift compound operators require `Int64`/`Byte` operands.

### Absolute value (`|x|`)
- `|x|` returns the absolute value of a numeric operand, preserving its type:
  `Int64|Byte|Float32|Float64|Decimal`.
- Equivalent to `abs(x)`/`abs_f64(x)` but uses absolute-value syntax.

### Comparisons (`== != < <= > >=`)
- Any two numeric types may be compared -> `Bool`.
- Same-type comparison for `Str` and `Bool` -> `Bool`.

### Logical (`and`, `or`, `not`)
- Operands must be `Bool` -> `Bool`.

### Bitwise (`& | ^ ~`)
- Operands must be `Int64`/`Byte` -> `Int64`.

### Unary (`-`, `not`, `~`)
- `-` (negation) works on `Int64`, `Byte`, `Float32`, `Float64`, preserving the
  operand type.
- `not` requires `Bool`.
- `~` (bitwise not) requires `Int64`.

### Assignment
- `var = expr` requires the expression type to be compatible with the variable's
  declared type (widening only). There are no `+=`/`-=` compound assignment
  operators; use `var = var + expr`.

## 6. Constants

- `const NAME: Type = value;` — compile-time constant. Top-level consts are
  visible in all procedures; block consts are scoped to their block.
- Constant values are type-checked against the declared type at compile time.

## 7. Built-in Functions

Representative built-ins (registered in the type context):

I/O: `print`, `println`, `eprintln` (Str) -> Int64.
File: `read_file`, `write_file`, `append_file`, `file_exists`, `delete_file`.
Strings: `str_concat`, `int_to_str`, `str_to_int`, `str_to_f64`, `str_len`, `str_upper`,
`str_lower`, `str_trim`, `str_split`, `strip_num`, `strip_let`, `strip_spec`,
`str_contains`, `str_starts_with`, `str_ends_with`, `str_find`, `str_replace`,
`str_slice`, `str_repeat`, `str_pad_left`, `str_pad_right`.
Math (Int64): `abs`, `min`, `max`, `pow`, `sqrt`, `eval`.
Math (Float64): `sqrt_f64`, `floor`, `ceil`, `round`, `sin`, `cos`, `fma`,
`abs_f64`, `min_f64`, `max_f64`, `pow_f64`.
Conversion: `int_to_f64`, `f64_to_int`, `str_to_f64`.
Random: `random(min: Int64, max: Int64) -> Int64`.
Time: `clock_ns`, `time_ns` -> Int64.
Collections: `vec_new/push/pop/get/set/len`, `map_new/insert/get/remove/len/keys/values`,
`set_new/insert/contains/remove/len/to_array`.

## 8. Structs and Fields

- `struct Name { field: Type, ... }` declares a struct.
- `Name { field: value, ... }` constructs a struct (expression or statement).
- `expr.field` accesses a field; the field must exist or it is a type error.
- Structs may be returned from procedures and passed as arguments.

## 9. Compiler Error Diagnostics

Type errors report the expected type, the actual type, the offending variable or
construct name, and a help suggestion. Example:

```
error: type error: expected Int64, found Float64: variable 'x' declared as Int64 but assigned Float64
  = help: ensure the expression type matches the variable type
```

## 10. Memory and Pointer Model

LPPO provides a safe, runtime-managed memory model. Addresses are **runtime handles**, not native pointers. Address 0 is reserved as null/invalid.

### Address Representation

Both the interpreter and C transpiler use a **unified sequential address model**:
- Addresses start at 1 and are allocated sequentially.
- Address 0 is reserved as null/invalid and will cause a runtime error if accessed.
- `addr_of(name)` returns a stable sequential address for a named variable.
- `alloc <T> x on stack [init]` allocates one sequential slot and initializes it.
- `alloc <T> x on heap [size]` allocates `size` sequential zeroed slots.

### Pointer Operations

| Operation | Semantics |
|-----------|-----------|
| `addr_of("name")` | Returns the stable address of the named variable. Allocates a slot if none exists. |
| `ptr_read(addr)` | Reads the value at `addr`. Errors if `addr` is null, invalid, or freed. |
| `ptr_write(addr, val)` | Writes `val` to `addr`. Errors if `addr` is null, invalid, or freed. |
| `ptr_offset(addr, off)` | Returns `addr + off` (pure arithmetic, no bounds check). |
| `alloc <T> x on stack [init]` | Allocates one slot, initializes to `init`, binds `x` to the address. |
| `alloc <T> x on heap [size]` | Allocates `size` zeroed slots, binds `x` to the base address. |
| `dealloc x` | Frees the slot at `x`'s address. Errors if null, invalid, or already freed. |

### Memory Safety

Both backends enforce the same safety rules using **generation counters**:
- **Use-after-free**: Reading or writing a freed address is a runtime error.
- **Double-free**: Deallocating an already-freed address is a runtime error.
- **Null address**: Accessing address 0 is a runtime error.
- **Invalid address**: Reading/writing an address that was never allocated is a runtime error.
- **Stale handle reuse**: After dealloc, the generation counter increments, so a stale handle cannot accidentally access newly allocated memory at the same address.

Error behavior differs by backend: the interpreter returns a type error; the C transpiler aborts via `lppo_rt_panic`. Both terminate the program.

### Parallel Execution (`parallel_for`)

`parallel_for(start, end, |i| body)` splits the iteration range across worker threads.

**Shared array mutation:** Variables of type `Arr<Int64>` that are captured by the closure are automatically converted to shared, mutex-protected arrays. `simd_insert(arr, idx, val)` mutates the array **in place** when the array is shared, so writes from different threads are visible after `parallel_for` completes.

**Determinism:** If each iteration writes to a distinct index, results are deterministic. If multiple iterations write to the same index, the final value is non-deterministic (last writer wins, subject to thread scheduling).

**Ownership:** Shared arrays are converted back to regular `Arr<Int64>` after `parallel_for` completes, with all mutations applied.

## 11. Known Compiler Limitations

- Error locations (exact source line/column) are not attached to type-checker
  errors; the AST nodes carry no source spans. Line/column reporting requires
  an AST span refactor.
- There are no global mutable variables; only global `const` declarations and
  procedures exist at program scope.
- Compound assignment operators (`+=`, `-=`, ...) are not supported; use
  `var = var op expr`.
- Local `const` declarations are type-checked but compile to no runtime
  operation; referencing a block-scoped constant at runtime will not resolve.
- The `for` loop requires an explicit type annotation on the loop variable
  (`for x: Int64 in ...`).
- `^` is bitwise XOR; exponentiation is `**`.
