---
title: LPPO: A Statically Typed Systems Language with Bytecode, C Transpilation, and Bare-Metal Targets
description: An overview of LPPO (Legible Programming Platform eXtensions), its syntax, type system, memory model, concurrency, compilation targets, runtimes, and command-line interface.
tags: lppo, systems-programming, bytecode, c-transpiler
canonical_url: https://github.com/lppo/lppo
---

# LPPO: A Statically Typed Systems Language

LPPO (Legible Programming Platform eXtensions) is a statically typed systems
programming language with zero-cost abstractions, explicit memory/ownership, and
first-class concurrency. It is implemented in Rust and compiles to portable
bytecode that runs on an embedded interpreter. The compiler can also transpile
source to C for native executables or emit LLVM IR.

The language is currently in alpha (readme version 0.2.4-alpha.6; Cargo package
version 5.3.0).

## Source Files and Entry Point

LPPO source files use one of three extensions:

- `.lppo` — source file
- `.lpph` — header file
- `.lph` — header file

A program's entry point is a public procedure named `main`:

```lppo
pub proc main() -> Void {
    out "Hello";
}
```

`out` writes a string to standard output. `input` reads a line into a declared
variable:

```lppo
pub proc main() -> Void {
    out "Name: ";
    input name: Str;
    out "Hello, ", name, "!";
}
```

## Variables and Mutability

Every variable, parameter, and constant carries an explicit type annotation.
Variables are immutable by default; `mut` marks a variable as mutable.

```lppo
let x: Int64 = 42;
let mut y: Int64 = 1;
```

Integer literals have type `Int64`; float literals have type `Float64`. Decimal
literals use a `d` suffix and have type `Decimal` (exact base-10 arithmetic
preserving scale), e.g. `20.00d`.

Widening assignment is allowed (a narrower numeric type may be assigned to a
wider declared type). Narrowing requires an explicit conversion.

## Types

LPPO provides the following built-in types:

| Category | Types |
|----------|-------|
| Integers | `Int64` (aliases `I64`, `Int`, `i64`), `Byte` (aliases `U8`, `UInt8`) |
| Floats | `Float64` (aliases `F64`, `Float`, `Double`, `f64`), `Float32` (alias `F32`) |
| Decimal | `Decimal` (aliases `DEC`, `dec`) |
| Bool | `Bool` (alias `BOOL8`) |
| Text | `Str` (aliases `STRPTR`, `String`, `str`), `Char` |
| Void | `Void` |
| Compound | `Arr<T>`, `Vec<T>`, `Map<K, V>`, `Set<T>`, `Option<T>`, `Result<T, E>`, `Tuple`, `Vector<Elem, LANES>`, `Ref<T>`, `Mut<T>`, `Own<T>`, `Fn(P...) -> R` |
| User-defined | structs, enums |

Keyword aliases are normalized by the compiler. Structs are declared and
constructed as follows:

```lppo
struct Point {
    x: Int64,
    y: Int64,
}

let p: Point = Point { x: 1, y: 2 };
out p.x;
```

## Control Flow

Supported control-flow constructs:

- `if` / `elif` / `else`
- `while`
- `for x: T in ...` (the loop variable requires an explicit type annotation)
- `loop`, `break`, `continue`
- `match`

Scope rules: procedures, structs, enums, and top-level `const` declarations live
in the global scope and are visible inside every procedure body. `let`
declarations introduce block-scoped locals, visible from their declaration to
the end of the enclosing block. Locals declared inside a block are not visible
after the block exits. There are no global mutable variables; only global
`const` declarations and procedures exist at program scope.

Example:

```lppo
const LIMIT: Int64 = 10;

pub proc main() -> Void {
    let mut i: Int64 = 0;
    while i < LIMIT {
        out i;
        i = i + 1;
    }
}
```

## Operators

Arithmetic operators: `+ - * / % **`. `**` is exponentiation; `^` is bitwise
XOR. Integer and float operands in the same expression promote to float.
Division by zero is a runtime type error.

Compound assignment (`+=`, `-=`, `*=`, `/=`, `%=`, `**=`, `&=`, `|=`, `^=`,
`<<=`, `>>=`) is shorthand for `target = target op value`; the target must be an
already-declared variable.

Comparison operators (`== != < <= > >=`) work between any two numeric types and
between same-typed `Str` and `Bool` operands, returning `Bool`.

Logical operators `and`, `or`, `not` require `Bool` operands. Bitwise operators
`& | ^ ~` require `Int64`/`Byte` operands. Unary `-` works on `Int64`, `Byte`,
`Float32`, `Float64`; `~` requires `Int64`; `not` requires `Bool`.

Assignment `var = expr` requires the expression type to be compatible with the
variable's declared type (widening only).

## Built-in Functions

The compiler registers built-in functions for I/O, file operations, string
manipulation, math, conversions, random numbers, time, and collections.

Representative built-ins:

- I/O: `print`, `println`, `eprintln` (Str) -> Int64
- File: `read_file`, `write_file`, `append_file`, `file_exists`, `delete_file`
- Strings: `str_concat`, `int_to_str`, `str_to_int`, `str_to_f64`, `str_len`,
  `str_upper`, `str_lower`, `str_trim`, `str_split`
- Math (Int64): `abs`, `min`, `max`, `pow`, `sqrt`, `eval`
- Math (Float64): `sqrt_f64`, `floor`, `ceil`, `round`, `sin`, `cos`, `fma`,
  `abs_f64`, `min_f64`, `max_f64`, `pow_f64`
- Conversion: `int_to_f64`, `f64_to_int`, `str_to_f64`
- Random: `random(min: Int64, max: Int64) -> Int64`
- Time: `clock_ns`, `time_ns` -> Int64
- Collections: `vec_new/push/pop/get/set/len`,
  `map_new/insert/get/remove/len/keys/values`,
  `set_new/insert/contains/remove/len/to_array`

Explicit conversions include `int_to_f64`, `f64_to_int`, and
`cast<ToType>(expr)`, which supports runtime casts such as `Int64 <-> Float64`,
`Int64 <-> Bool`, `Int64 <-> Str`, and `Str -> Int64`.

## Memory Model

LPPO uses a safe, runtime-managed memory model. Addresses are runtime handles,
not native pointers. Address 0 is reserved as null/invalid and accessing it is a
runtime error.

Both the interpreter and the C transpiler use a unified sequential address model:
addresses start at 1 and are allocated sequentially.

| Operation | Semantics |
|-----------|-----------|
| `addr_of("name")` | Returns the stable address of a named variable |
| `ptr_read(addr)` | Reads the value at `addr` |
| `ptr_write(addr, val)` | Writes `val` to `addr` |
| `ptr_offset(addr, off)` | Returns `addr + off` (pure arithmetic) |
| `alloc <T> x on stack [init]` | Allocates one stack slot |
| `alloc <T> x on heap [size]` | Allocates `size` zeroed heap slots |
| `dealloc x` | Frees the slot at `x`'s address |

Memory safety is enforced with generation counters:

- Use-after-free: reading or writing a freed address is a runtime error.
- Double-free: deallocating an already-freed address is a runtime error.
- Null address: accessing address 0 is a runtime error.
- Invalid address: reading or writing an address that was never allocated is a
  runtime error.
- Stale handle reuse: after deallocation the generation counter increments, so a
  stale handle cannot access newly allocated memory at the same address.

The interpreter returns a type error on violation; the C transpiler aborts via
`lppo_rt_panic`. Both terminate the program.

Explicit memory keywords include `alloc`/`dealloc`, `ref`/`deref`,
`move`/`copy`, `borrow`/`own`, and `mut`, with heap and stack allocation
available.

## Concurrency

LPPO supports first-class concurrency through `async`/`await`, `spawn`/`join`,
and `parallel`.

`parallel_for(start, end, |i| body)` splits an iteration range across worker
threads. Captured variables of type `Arr<Int64>` are automatically converted to
shared, mutex-protected arrays. `simd_insert(arr, idx, val)` mutates the array
in place when shared, so writes from different threads are visible after
`parallel_for` completes.

Determinism holds when each iteration writes to a distinct index. When multiple
iterations write to the same index, the final value is non-deterministic (last
writer wins, subject to thread scheduling). Shared arrays are converted back to
regular `Arr<Int64>` after `parallel_for` completes, with all mutations applied.

## Compilation Targets

LPPO supports multiple execution paths:

1. **Bytecode interpreter** — source compiles to portable bytecode executed by
   the embedded interpreter (`lppo <source.lppo>` or `lppo run <source.lppo>`).
2. **C transpilation** — source transpiles to C for a native executable
   (`lppo build <source.lppo>`), with options to emit C source (`--emit-c`) or
   LLVM IR (`--emit-llvm`).
3. **Bundled executable** — bytecode bundled into a self-contained executable
   (`lppo --compile <out> <source.lppo>`), with optional raw bytecode emission
   (`--bytecode-out <file>`).

Build options include optimization levels `-O <0-3>`, `-Os`, `-Oz`,
`--ffunction-sections`, `--fdata-sections`, `--gc-sections`, `--strip`,
`--static`, and `--release`.

The `profile` command runs a source file with profiling and prints a timing
report (`lppo profile <source.lppo> [--json] [-o <out>]`).

## Runtimes

LPPO ships two runtimes:

- `lppo-rt` — embedded C FFI runtime providing print, input, heap, arrays, maps,
  sets, JSON, strings, math, color, file I/O, and system operations.
## Command-Line Interface

The `lppo` CLI provides the following commands:

| Command | Purpose |
|---------|---------|
| `lppo <source.lppo>` | Run a source file via the bytecode interpreter |
| `lppo run <source.lppo>` | Explicit run mode via the interpreter |
| `lppo profile <source.lppo> [--json] [-o <out>]` | Run with profiling and print a timing report |
| `lppo build <source.lppo> [...]` | Transpile source to a native executable via C, or emit C source / LLVM IR |
| `lppo --compile <out> <source.lppo>` | Bundle bytecode into a self-contained executable |
| `lppo --compile-out <out> <source.lppo>` | Alias for `--compile` |
| `lppo --compile <out> <source.lppo> --bytecode-out <file>` | Emit raw bytecode to `<file>` |
| `lppo project init <name> [--path <path>]` | Scaffold a new project |
| `lppo project build [options]` | Project-level build |
| `lppo project run [--entry <entry>]` | Run project entry point |
| `lppo project debug [--entry <entry>]` | Debug project entry point |
| `lppo project format [--check] [files...]` | Format source files |
| `lppo project git <args...>` | Project git operations |
| `lppo project pkg <args...>` | Package management within a project |
| `lppo pkg <subcommand>` | Package management (search, install, remove, list, info, build, update, repo) |
| `lppo update` | Update lppo from GitHub |
| `lppo version` / `--version`, `-V` | Print version information |
| `lppo fmt` | Format source files |

LPPO also ships a standalone `version-cli` binary for version tracking, with
commands such as `show`, `tui`, `set`, `bump-build`, `channel`, `reset-build`,
`version`, `sync`, `release`, and `help`.

Installation is via `cargo build --release`, which copies the binary to
`~/.LPPO/bin/lppo` and adds it to PATH on first run.

## Package Management

LPPO includes a package manager (`lppo pkg`) that resolves, installs, builds,
and links LPPO packages. Packages are Rust crates exposing an LPPO-facing FFI
interface, registered in a repository index and installed into a local package
store.

Packages declare exported functions with LPPO-facing types. The FFI type
mapping is:

| LPPO type | FFI representation |
|-----------|-------------------|
| `Int64` | `i64` |
| `Bool` | `i1` (zero-extended to `i64` in FFI) |
| `Str` | `*mut i8` (null-terminated, heap-allocated) |
| `Void` | `()` |

Packages are imported in LPPO source with `use <package>;`:

```lppo
use sha256;

pub proc main() -> Void {
    out sha256("hello world");
}
```

## Visual Builder

LPPO ships with a visual block-based builder located in `builder/`. It is a
Scratch-like block editor built on Blockly that lets users assemble LPPO
programs by connecting blocks instead of writing text, then generates LPPO
source from the arrangement.

### Components

- `index.html` — page layout: a block palette, a workspace, a generated-source
  panel, an executor output panel, and a toolbar with Run, Stop, Clear, and
  Download `.lppo` actions plus an example selector.
- `app.js` — Blockly setup, block definitions, code generation from blocks to
  LPPO source, example loading, and UI wiring (run/stop/copy/download).
- `server.js` — Node.js HTTP backend (default port `8765`) that receives
  generated LPPO source, writes it to a temp file, spawns the `lppo` binary to
  execute it, and returns stdout/stderr/exit code as JSON. It exposes `/run`
  and `/stop` endpoints.
- `style.css` — styles for the editor surface.
- `blockly.min.js` — the Blockly library bundled with the builder.

### Block categories

The builder exposes block categories matching LPPO language features:

- Output — `out` statements
- Input — `input` statements
- Variables — declare, assign, and read variables
- Control — `if`, `while`, `for`, `loop`, `break`, `continue`
- Logic — comparisons, `and`/`or`, `not`
- Math — arithmetic operators and numeric literals
- Text — string literals
- Functions — procedure definitions, calls, and returns
- Arrays — array literals and element access
- Memory — `alloc` and `dealloc`

Each block maps to one or more LPPO constructs. For example, an `if` block
generates `if <cond> { ... }`, and a procedure-definition block generates
`pub proc <name>(<args>) -> <ret> { ... }`.

### Code generation

`app.js` walks the Blockly workspace top-level blocks and emits LPPO source.
If no top-level procedure definition is present, the generated statements are
wrapped in an implicit `pub proc main() -> Void { ... }`. The generated source
is displayed in the source panel and can be copied or downloaded as a `.lppo`
file for use with the `lppo` CLI.

### Operation

The builder backend (`server.js`) is started separately and listens on
`http://127.0.0.1:8765` by default (configurable via `PORT`). The frontend
sends generated source to `POST /run`; the server writes it to a temporary
`.lppo` file, invokes the `lppo` binary on it, captures output, and returns a
JSON response. `POST /stop` terminates a running program. The `LPPO_BIN`
environment variable overrides the path to the `lppo` binary.

The builder is a visual front-end for generating and running LPPO source; it
does not alter the language semantics — all generated programs are subject to
the same type rules, memory model, and execution behavior described above.


## Compiler Limitations

Known limitations of the compiler include:

- Error locations (exact source line and column) are not attached to type-checker
  errors; AST nodes carry no source spans.
- There are no global mutable variables; only global `const` declarations and
  procedures exist at program scope.
- Compound assignment operators are not supported; use `var = var op expr`.
- Local `const` declarations are type-checked but compile to no runtime
  operation.
- The `for` loop requires an explicit type annotation on the loop variable.
- `^` is bitwise XOR; exponentiation is `**`.

Type errors report the expected type, the actual type, the offending variable or
construct name, and a help suggestion:

```
error: type error: expected Int64, found Float64: variable 'x' declared as Int64 but assigned Float64
  = help: ensure the expression type matches the variable type
```

## Summary

LPPO is a statically typed systems language that executes through a portable
bytecode interpreter and can transpile to C for native executables. It features
explicit types, an explicit memory/ownership model with generation-counted
safety, first-class concurrency, structs and enums, generics, traits,
lifetimes, a built-in function library, a command-line interface with build and
profiling options, a runtime (`lppo-rt`), and a package manager for FFI-backed
packages.
