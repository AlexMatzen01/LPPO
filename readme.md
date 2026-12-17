# LPPO — Legible Programming Platform eXtensions

**Version:** 0.2.4-alpha.4 (alpha)

LPPO is a statically typed systems programming language with zero-cost abstractions, explicit memory/ownership, and first-class concurrency. It compiles to portable bytecode executed by an embedded interpreter, transpiles to C for native executables, and targets bare-metal x86_64 kernels.

## Language at a glance

- File extensions: `.lppo`, `.lpph`, `.lph`
- Entry point: `pub proc main() -> Void { ... }`
- Output: `out "Hello";`
- Input: `input name: Str;`
- Variables: `let x: Int64 = 42;`, `let mut y: Int64 = 1;`
- Memory: `alloc`/`dealloc`, `ref`/`deref`, `move`/`copy`, `borrow`/`own`, `mut`, heap/stack
- Control flow: `if`/`elif`/`else`, `while`, `for ... in`, `loop`, `break`, `continue`, `match`
- Types: `Int64`, `Bool`, `Str`, `Arr<T>`, `Void`, `Option<T>`, `Result<T, E>`, `Map<K, V>`, `Set<T>`, `Fn(...) -> R`, structs, enums, traits, generics, lifetimes
- Concurrency: `async`/`await`, `spawn`/`join`, `parallel`

## Example

```lppo
pub proc main() -> Void {
    out "Name: ";
    input name: Str;
    out "Hello, ", name, "!";
}
```

## CLI

```
lppo - Legible Programming Platform eXtensions
version: 0.2.3-alpha.1

USAGE:
    lppo [OPTIONS] <COMMAND> [ARGS]
    lppo <source.lppo>

OPTIONS:
    --debug        Enable debug output
    --help, -h     Print this help message
    --version, -V  Print version information

COMMANDS:
    run <source.lppo>             Execute a .lppo source file via the interpreter
    profile <source.lppo> [--json] [-o <out>]  Run with profiling and print a report
    build <source.lppo> [-o <out>] [-O <0-3>] [-Os] [-Oz]
                    [--emit-c] [--emit-llvm]
                    [--ffunction-sections] [--fdata-sections]
                    [--gc-sections] [--strip] [--static]
                    [--release]    Transpile source to a native executable via C
    --compile <out> <source.lppo>   Compile source to a bundled executable
    --compile-out <out> <source.lppo>  Alias for compile (alias)
    --bytecode-out <file>           With --compile/--compile-out, emit raw bytecode to <file>
    --compile-bare-metal <out> <source.lppo>  Compile to a bare-metal x86_64 executable
    project <subcommand>          Project management (init, build, run, debug, format, git, pkg)
    pkg <subcommand>              Package management
    update                        Update lppo from GitHub
    version                       Print version information

If no command is given and the running executable contains an embedded
program (created with `lppo compile`), it is executed.
```

### Command reference

| Command | Purpose |
|---------|---------|
| `lppo <source.lppo>` | Run a source file via the bytecode interpreter |
| `lppo run <source.lppo>` | Explicit run mode (execute a `.lppo` source file via the interpreter) |
| `lppo profile <source.lppo> [--json] [-o <out>]` | Run with profiling and print a timing report |
| `lppo build <source.lppo> [-o <out>] [-O <0-3>] [-Os] [-Oz] [--emit-c] [--emit-llvm] [--ffunction-sections] [--fdata-sections] [--gc-sections] [--strip] [--static] [--release]` | Transpile source to a native executable via C, or emit C source / LLVM IR |
| `lppo --compile <out> <source.lppo>` | Bundle bytecode into a self-contained executable |
| `lppo --compile-out <out> <source.lppo>` | Alias for `--compile` |
| `lppo --compile <out> <source.lppo> --bytecode-out <file>` | Emit raw bytecode to `<file>` instead of bundling |
| `lppo --compile-bare-metal <out> <source.lppo>` | Compile to a bare-metal x86_64 kernel/executable |
| `lppo project init <name> [--path <path>]` | Scaffold a new project (`lppo.toml`, `src/main.lppo`) |
| `lppo project build [options]` | Project-level build |
| `lppo project run [--entry <entry>]` | Run project entry point |
| `lppo project debug [--entry <entry>]` | Debug project entry point |
| `lppo project format [--check] [files...]` | Format source files |
| `lppo project git <args...>` | Project git operations |
| `lppo project pkg <args...>` | Package management within project |
| `lppo pkg search <query>` | Search available packages |
| `lppo pkg install <package>` | Install a package (and regenerate the index) |
| `lppo pkg remove <name>` | Remove an installed package |
| `lppo pkg list` | List installed packages |
| `lppo pkg info <name>` | Show package details (installed or available) |
| `lppo pkg build <name>` | Build a package from source |
| `lppo pkg update [name]` | Update a package (or all) |
| `lppo pkg repo list` | List configured repositories |
| `lppo pkg repo add <name> <url> <git\|path>` | Add a repository |
| `lppo pkg repo remove <name>` | Remove a repository |
| `lppo update` | Update lppo from GitHub |
| `lppo version` / `--version`, `-V` | Print version information |
| `lppo fmt` | Format source files |

### version-cli

LPPO also ships a standalone `version-cli` binary for version tracking:

```
Usage: version-cli [COMMAND]

Commands:
  show         Show the current version state
  tui          Launch the interactive TUI
  set          Set the version manually (major minor patch)
  bump-build   Bump the build number automatically
  channel      Set the release channel (alpha|beta|release)
  reset-build  Reset the build number to 0
  version      Save state and print the full version string
  sync         Sync version state from the latest GitHub release tag
  release      Create a GitHub release for the current version
  help         Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

## Runtimes

- `lppo-rt` — embedded C FFI runtime (print, input, heap, arrays, maps, sets, JSON, strings, math, color, file I/O, system)
- `lppo-bare-rt` — bare-metal kernel runtime for x86_64 (VGA, serial, keyboard, paging, GDT/IDT, port I/O)

## Installation

```sh
cargo build --release
# copies the binary to ~/.LPPO/bin/lppo and adds it to PATH on first run
```

## Documentation

See `docs/index.html` for the full language reference, standard library, and interactive guides.

## License

See the repository for license information.
