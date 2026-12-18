//! Target machine, optimization passes, and object/IR emission.
//!
//! Compiles C source code to native object files or linked executables
//! using the system C compiler (`cc`).

use crate::ast::TypeAnnotation;
use crate::pkg::native::NativeRegistry;
use crate::runtime::ProcedureBody;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Optimization level, mapped from the CLI `-O` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptimizationLevel {
    #[default]
    O0,
    O1,
    O2,
    O3,
    /// Optimize for code size.
    Os,
    /// Optimize aggressively for code size (Clang).
    Oz,
}

impl std::fmt::Display for OptimizationLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_cc_flag())
    }
}

impl OptimizationLevel {
    pub fn from_u8(n: u8) -> Result<Self, String> {
        match n {
            0 => Ok(OptimizationLevel::O0),
            1 => Ok(OptimizationLevel::O1),
            2 => Ok(OptimizationLevel::O2),
            3 => Ok(OptimizationLevel::O3),
            n => Err(format!("invalid optimization level: {}", n)),
        }
    }

    /// Parse a `-O*` style flag (`-O2`, `-Os`, `-Oz`, ...).
    pub fn parse(flag: &str) -> Result<Self, String> {
        match flag {
            "-O0" => Ok(OptimizationLevel::O0),
            "-O1" => Ok(OptimizationLevel::O1),
            "-O2" => Ok(OptimizationLevel::O2),
            "-O3" => Ok(OptimizationLevel::O3),
            "-Os" => Ok(OptimizationLevel::Os),
            "-Oz" => Ok(OptimizationLevel::Oz),
            other => Err(format!("unknown optimization flag: {}", other)),
        }
    }
    pub fn to_cc_flag(self) -> &'static str {
        match self {
            OptimizationLevel::O0 => "-O0",
            OptimizationLevel::O1 => "-O1",
            OptimizationLevel::O2 => "-O2",
            OptimizationLevel::O3 => "-O3",
            OptimizationLevel::Os => "-Os",
            OptimizationLevel::Oz => "-Oz",
        }
    }
}

/// Target configuration.
#[derive(Debug, Clone)]
pub struct TargetConfig {
    pub triple: String,
    pub cpu: String,
    pub features: String,
    pub opt_level: OptimizationLevel,
    /// `-ffunction-sections`: one ELF section per function.
    pub function_sections: bool,
    /// `-fdata-sections`: one ELF section per global/static.
    pub data_sections: bool,
    /// `-Wl,--gc-sections`: drop unreferenced sections at link time.
    pub gc_sections: bool,
    /// `-Wl,-s`: strip symbols/debug info at link time.
    pub strip: bool,
    /// `-static`: fully static link (dynamic is the default).
    pub static_link: bool,
    /// `-fno-asynchronous-unwind-tables`: drop unwind tables for smaller binaries.
    pub no_unwind_tables: bool,
    /// `-fno-exceptions`: disable exception handling tables for smaller binaries.
    pub no_exceptions: bool,
    /// `-ffast-math`: allow aggressive floating-point reassociation (opt-in, changes semantics).
    pub fast_math: bool,
    /// `-flto`: link-time optimization across translation units.
    pub lto: bool,
    /// `-march=native`: tune for the host CPU (opt-in, non-portable binaries).
    pub native_arch: bool,
    /// Extra shared/static libraries to link into the executable (e.g. package
    /// `.so` artifacts for native package functions).
    pub extra_link_libs: Vec<PathBuf>,
    /// External C declarations for native package functions (e.g.
    /// `extern int64_t net_tcp_bind(int64_t);`).
    pub native_decls: Vec<String>,
}

impl TargetConfig {
    /// Code-generation flags shared by object and executable builds.
    pub fn codegen_flags(&self) -> Vec<&'static str> {
        let mut flags = vec![self.opt_level.to_cc_flag()];
        if self.function_sections {
            flags.push("-ffunction-sections");
        }
        if self.data_sections {
            flags.push("-fdata-sections");
        }
        if self.no_unwind_tables {
            flags.push("-fno-asynchronous-unwind-tables");
        }
        if self.no_exceptions {
            flags.push("-fno-exceptions");
        }
        if self.fast_math {
            flags.push("-ffast-math");
        }
        if self.native_arch {
            flags.push("-march=native");
        }
        flags
    }

    /// Extra flags applied only when linking an executable.
    pub fn link_flags(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.lto {
            flags.push("-flto");
        }
        if self.gc_sections {
            flags.push("-Wl,--gc-sections");
        }
        if self.strip {
            flags.push("-Wl,-s");
        }
        if self.static_link {
            flags.push("-static");
        }
        flags
    }
}

impl Default for TargetConfig {
    fn default() -> Self {
        TargetConfig {
            triple: "x86_64-unknown-linux-gnu".to_string(),
            cpu: "x86-64".to_string(),
            features: "".to_string(),
            opt_level: OptimizationLevel::default(),
            function_sections: false,
            data_sections: false,
            gc_sections: false,
            strip: false,
            static_link: false,
            no_unwind_tables: false,
            no_exceptions: false,
            fast_math: false,
            lto: false,
            native_arch: false,
            extra_link_libs: Vec::new(),
            native_decls: Vec::new(),
        }
    }
}

/// Compile procedures to C source code string.
pub fn compile_to_c_source(
    procedures: &HashMap<String, ProcedureBody>,
) -> Result<String, String> {
    crate::codegen_c::compile_program_to_c(procedures, &[])
}

/// Compile procedures to LLVM IR by transpiling to C and invoking
/// `clang -S -emit-llvm`. Writes human-readable LLVM IR (`.ll`) to `out_path`.
pub fn compile_to_llvm(
    procedures: &HashMap<String, ProcedureBody>,
    config: &TargetConfig,
    out_path: &Path,
) -> Result<(), String> {
    let c_source = crate::codegen_c::compile_program_to_c(procedures, &config.native_decls)?;

    // Write C source to a temp file
    let temp_c = std::env::temp_dir().join(format!("lppo_{}.c", std::process::id()));
    std::fs::write(&temp_c, &c_source)
        .map_err(|e| format!("failed to write temp C file: {}", e))?;

    // Emit LLVM IR via clang: C source -> LLVM IR text.
    // Targeting flags (triple/cpu/features) are forwarded so the IR targets
    // the intended machine instead of the host default.
    let mut cmd = std::process::Command::new("clang");
    cmd.arg("-S").arg("-emit-llvm").arg(&temp_c).arg("-o").arg(out_path);
    cmd.arg(format!("--target={}", config.triple));
    cmd.arg(format!("-march={}", config.cpu));
    if !config.features.is_empty() {
        cmd.arg(format!("-m{}", config.features));
    }
    for flag in config.codegen_flags() {
        cmd.arg(flag);
    }

    let status = cmd.status().map_err(|e| format!("clang failed: {}", e))?;
    if !status.success() {
        return Err(format!("LLVM emission failed with status: {:?}", status));
    }

    // Clean up temp file
    let _ = std::fs::remove_file(&temp_c);

    Ok(())
}

/// Compile procedures to a native object file at `out_path`.
pub fn compile_to_object(
    procedures: &HashMap<String, ProcedureBody>,
    config: &TargetConfig,
    out_path: &Path,
) -> Result<(), String> {
    let c_source = crate::codegen_c::compile_program_to_c(procedures, &config.native_decls)?;

    // Write C source to a temp file
    let temp_c = std::env::temp_dir().join(format!("lppo_{}.c", std::process::id()));
    std::fs::write(&temp_c, &c_source)
        .map_err(|e| format!("failed to write temp C file: {}", e))?;

    // Compile to object file
    let mut cmd = std::process::Command::new("cc");
    cmd.arg("-c").arg(&temp_c).arg("-o").arg(out_path);
    for flag in config.codegen_flags() {
        cmd.arg(flag);
    }

    let status = cmd.status().map_err(|e| format!("compiler failed: {}", e))?;
    if !status.success() {
        return Err(format!("compilation failed with status: {:?}", status));
    }

    // Clean up temp file
    let _ = std::fs::remove_file(&temp_c);

    Ok(())
}

/// Compile procedures to a linked executable at `out_path`,
/// linking against the LPPO runtime (`lppo-rt`).
///
/// Pipeline: LPPO bytecode -> C source -> LLVM IR (via `clang -S -emit-llvm`)
/// -> linked executable (via `clang`). Targeting flags (triple/arch/features)
/// from `TargetConfig` are forwarded so the IR targets the intended machine.
pub fn compile_to_executable(
    procedures: &HashMap<String, ProcedureBody>,
    config: &TargetConfig,
    out_path: &Path,
) -> Result<(), String> {
    let c_source = crate::codegen_c::compile_program_to_c(procedures, &config.native_decls)?;

    // Write C source to a temp file
    let temp_c = std::env::temp_dir().join(format!("lppo_{}.c", std::process::id()));
    std::fs::write(&temp_c, &c_source)
        .map_err(|e| format!("failed to write temp C file: {}", e))?;

    // Emit LLVM IR to a temp .ll file
    let temp_ll = std::env::temp_dir().join(format!("lppo_{}.ll", std::process::id()));

    let mut ir_cmd = std::process::Command::new("clang");
    ir_cmd.arg("-S").arg("-emit-llvm").arg(&temp_c).arg("-o").arg(&temp_ll);
    ir_cmd.arg(format!("--target={}", config.triple));
    ir_cmd.arg(format!("-march={}", config.cpu));
    if !config.features.is_empty() {
        ir_cmd.arg(format!("-m{}", config.features));
    }
    for flag in config.codegen_flags() {
        ir_cmd.arg(flag);
    }

    let status = ir_cmd.status().map_err(|e| format!("clang failed: {}", e))?;
    if !status.success() {
        return Err(format!("LLVM emission failed with status: {:?}", status));
    }

    // Locate the lppo-rt static library
    let rt_lib = locate_lppo_rt()?;

    // Link the LLVM IR into an executable via clang, linking the lppo-rt runtime.
    let mut link_cmd = std::process::Command::new("clang");
    link_cmd.arg(&temp_ll).arg(&rt_lib).arg("-o").arg(out_path).arg("-lm").arg("-lpthread");
    for lib in &config.extra_link_libs {
        link_cmd.arg(lib);
    }
    for flag in config.link_flags() {
        link_cmd.arg(flag);
    }

    let status = link_cmd.status().map_err(|e| format!("linker failed: {}", e))?;
    if !status.success() {
        return Err(format!("linking failed with status: {:?}", status));
    }

    // Clean up temp files
    let _ = std::fs::remove_file(&temp_c);
    let _ = std::fs::remove_file(&temp_ll);

    Ok(())
}

/// Locate the lppo-rt static library.
fn locate_lppo_rt() -> Result<std::path::PathBuf, String> {
    if let Ok(path) = std::env::var("LPPO_RT_LIB") {
        let p = std::path::PathBuf::from(&path);
        if p.exists() {
            return Ok(p);
        }
        return Err(format!("LPPO_RT_LIB points at a missing file: {}", path));
    }

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("liblppo_rt.a"));
        }
    }
    if let Ok(dir) = std::env::current_dir() {
        for sub in ["target/debug", "target/release", "target/debug/deps", "target/release/deps"] {
            candidates.push(dir.join(sub).join("liblppo_rt.a"));
        }
    }

    for c in candidates {
        if c.exists() {
            return Ok(c);
        }
    }

    Err("lppo_rt library not found. Set LPPO_RT_LIB or run `cargo build -p lppo-rt`.".to_string())
}

/// Convert a `TypeAnnotation` to a C type string for native function params/returns.
fn type_annotation_to_c_type(ty: &TypeAnnotation) -> String {
    match ty {
        TypeAnnotation::Void => "void".to_string(),
        TypeAnnotation::Str => "char*".to_string(),
        TypeAnnotation::Arr(_) => "int64_t*".to_string(),
        // All scalar/tagged values are passed as int64_t at the ABI level.
        TypeAnnotation::Int64
        | TypeAnnotation::Float
        | TypeAnnotation::Float32
        | TypeAnnotation::Float64
        | TypeAnnotation::Decimal
        | TypeAnnotation::Bool
        | TypeAnnotation::Byte
        | TypeAnnotation::Char
        | TypeAnnotation::Tuple(_)
        | TypeAnnotation::Map(..)
        | TypeAnnotation::Set(_)
        | TypeAnnotation::Vector { .. }
        |         TypeAnnotation::Option(_)
        | TypeAnnotation::Result(..)
        | TypeAnnotation::Custom(_)
        | TypeAnnotation::Ref(_, _)
        | TypeAnnotation::Own(_)
        | TypeAnnotation::Mut(_)
        | TypeAnnotation::Generic(..)
        | TypeAnnotation::TypeParam(_)
        | TypeAnnotation::Fn { .. } => "int64_t".to_string(),
    }
}

/// Build `extern` C declarations for every registered native package function.
pub fn native_decls() -> Vec<String> {
    let all = NativeRegistry::all_cloned();
    let mut decls = Vec::new();
    for func in all {
        let ret = type_annotation_to_c_type(&func.return_type);
        let params: Vec<String> = func
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let name = if p == &TypeAnnotation::Void {
                    "void".to_string()
                } else {
                    format!("{} v{}", type_annotation_to_c_type(p), i)
                };
                name
            })
            .collect();
        let params_str = if params.is_empty() {
            "void".to_string()
        } else {
            params.join(", ")
        };
        decls.push(format!("extern {} {}({});", ret, func.name, params_str));
    }
    decls
}
