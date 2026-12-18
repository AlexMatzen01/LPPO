/// Type checking for LPPO programs
/// Validates types across expressions, statements, and procedure calls
use std::collections::{HashMap, HashSet};

use crate::ast::{
    AssignmentOp, BinaryOp, EnumDef, Expr, ImplBlock, Procedure, Program, QualifiedName, Statement,
    StructDef, TraitDef, TypeAnnotation, UnaryOp,
};
use crate::error::{LppoError, LppoResult};
use crate::pkg::library::PackageContext;
use crate::pkg::native::NativeRegistry;

use crate::ast::OwnershipKind;

/// Ownership state for tracking moves, borrows, and drops
#[derive(Debug, Clone, PartialEq)]
enum OwnershipState {
    Owned,
    Moved,
    Borrowed {
        mutable: bool,
    },
    Dropped,
}

/// Kind of borrow (shared/immutable or exclusive/mutable)
#[derive(Debug, Clone, PartialEq)]
enum BorrowKind {
    Imm,
    Mut,
}

/// Information about an active borrow
#[derive(Debug, Clone)]
struct BorrowInfo {
    kind: BorrowKind,
    scope_level: u32,
}

/// Type context for tracking variable and procedure types
#[derive(Debug, Clone)]
pub struct TypeContext {
    /// Variables in current scope with their types
    variables: HashMap<String, TypeAnnotation>,
    /// Ownership state of variables
    ownership: HashMap<String, (OwnershipKind, OwnershipState)>,
    /// Active borrows: variable -> list of borrows
    borrows: HashMap<String, Vec<BorrowInfo>>,
    /// Procedure signatures: name -> (param_types, return_type)
    procedures: HashMap<String, (Vec<TypeAnnotation>, Vec<Option<Expr>>, TypeAnnotation)>,
    /// Struct definitions
    structs: HashMap<String, StructDef>,
    /// Enum definitions
    enums: HashMap<String, EnumDef>,
    /// Parent scope for nested contexts
    parent: Option<Box<TypeContext>>,
    /// Current scope nesting level (for borrow lifetime tracking)
    scope_level: u32,
    /// Variables allocated on the heap (need explicit deallocation)
    heap_allocated: HashSet<String>,
    /// Whether we are inside an unsafe block (bypasses borrow checker)
    in_unsafe: bool,
    /// Variables declared at each scope level, for cleanup on scope exit
    scope_vars: HashMap<u32, Vec<String>>,
    /// Compile-time constants: name -> (type, value)
    constants: HashMap<String, (TypeAnnotation, Expr)>,
    /// Generic type parameters in scope (e.g. T, U). Used to distinguish
    /// `Custom("T")` (a type parameter placeholder) from `Custom("MyStruct")`
    /// (a concrete struct/enum type).
    type_params: HashSet<String>,
    /// Trait definitions: name -> TraitDef
    traits: HashMap<String, TraitDef>,
    /// Implementation blocks (trait impls and inherent impls)
    impls: Vec<ImplBlock>,
}

impl TypeContext {
    pub fn new() -> Self {
        TypeContext {
            variables: HashMap::new(),
            ownership: HashMap::new(),
            borrows: HashMap::new(),
            procedures: HashMap::new(),
            structs: HashMap::new(),
            enums: HashMap::new(),
            parent: None,
            scope_level: 0,
            heap_allocated: HashSet::new(),
            in_unsafe: false,
            scope_vars: HashMap::new(),
            constants: HashMap::new(),
            type_params: HashSet::new(),
            traits: HashMap::new(),
            impls: Vec::new(),
        }
    }

    /// Create a child scope
    pub fn child(&self) -> Self {
        TypeContext {
            variables: HashMap::new(),
            ownership: HashMap::new(),
            borrows: HashMap::new(),
            procedures: self.procedures.clone(),
            structs: self.structs.clone(),
            enums: self.enums.clone(),
            parent: Some(Box::new(self.clone())),
            scope_level: self.scope_level + 1,
            heap_allocated: self.heap_allocated.clone(),
            in_unsafe: self.in_unsafe,
            scope_vars: HashMap::new(),
            constants: HashMap::new(),
            type_params: self.type_params.clone(),
            traits: self.traits.clone(),
            impls: self.impls.clone(),
        }
    }

    /// Enter a new scope level (increment scope counter)
    pub fn enter_scope(&mut self) {
        self.scope_level += 1;
    }

    /// Exit the current scope: end all borrows at this level and drop heap-allocated vars
    pub fn exit_scope(&mut self) {
        // End all borrows at the current scope level
        for borrows_list in self.borrows.values_mut() {
            borrows_list.retain(|b| b.scope_level < self.scope_level);
        }
        self.borrows.retain(|_, v| !v.is_empty());

        // Drop variables declared at this scope level
        if let Some(vars) = self.scope_vars.remove(&self.scope_level) {
            for var in &vars {
                let _ = self.mark_dropped(var);
                self.heap_allocated.remove(var);
                self.variables.remove(var);
                self.ownership.remove(var);
            }
        }

        self.scope_level -= 1;
    }

    /// Mark a variable as heap-allocated (needs explicit deallocation at drop)
    pub fn mark_heap_allocated(&mut self, name: String) {
        self.heap_allocated.insert(name);
    }

    /// Check if a variable is heap-allocated
    pub fn is_heap_allocated(&self, name: &str) -> bool {
        self.heap_allocated.contains(name)
            || self
                .parent
                .as_ref()
                .map_or(false, |p| p.is_heap_allocated(name))
    }

    /// Register a generic type parameter name as in scope.
    pub fn add_type_param(&mut self, name: String) {
        self.type_params.insert(name);
    }

    /// Check whether `name` is a generic type parameter in scope.
    pub fn is_type_param(&self, name: &str) -> bool {
        self.type_params.contains(name)
            || self
                .parent
                .as_ref()
                .map_or(false, |p| p.is_type_param(name))
    }

    /// Resolve a type annotation: if it is `Custom(name)` and `name` is a type
    /// parameter in scope, return `TypeParam(name)` instead.
    pub fn resolve_type_param(&self, typ: TypeAnnotation) -> TypeAnnotation {
        match &typ {
            TypeAnnotation::Custom(name) if self.is_type_param(name) => {
                TypeAnnotation::TypeParam(name.clone())
            }
            _ => typ,
        }
    }

    /// Resolve a type annotation against an explicit set of type parameter names
    /// (used during first-pass registration, before type params are in scope).
    pub fn resolve_type_param_with_names(
        &self,
        typ: TypeAnnotation,
        type_param_names: &HashSet<String>,
    ) -> TypeAnnotation {
        match &typ {
            TypeAnnotation::Custom(name) if type_param_names.contains(name) => {
                TypeAnnotation::TypeParam(name.clone())
            }
            _ => typ,
        }
    }

    /// Add a variable to current scope with ownership tracking
    pub fn add_variable(&mut self, name: String, typ: TypeAnnotation) {
        self.add_variable_with_ownership(name, typ, OwnershipKind::Own);
    }

    /// Add a variable with explicit ownership
    pub fn add_variable_with_ownership(
        &mut self,
        name: String,
        typ: TypeAnnotation,
        ownership_kind: OwnershipKind,
    ) {
        self.variables.insert(name.clone(), typ);
        self.ownership
            .insert(name.clone(), (ownership_kind, OwnershipState::Owned));
        self.scope_vars
            .entry(self.scope_level)
            .or_default()
            .push(name);
    }

    /// Look up a variable type
    pub fn get_variable(&self, name: &str) -> Option<&TypeAnnotation> {
        self.variables
            .get(name)
            .or_else(|| self.parent.as_ref().and_then(|p| p.get_variable(name)))
    }

    /// Register a compile-time constant.
    pub fn add_constant(&mut self, name: String, typ: TypeAnnotation, value: Expr) {
        self.constants.insert(name, (typ, value));
    }

    /// Look up a compile-time constant by name.
    pub fn get_constant(&self, name: &str) -> Option<&(TypeAnnotation, Expr)> {
        self.constants
            .get(name)
            .or_else(|| self.parent.as_ref().and_then(|p| p.get_constant(name)))
    }

    /// Check if a variable has been moved
    pub fn is_moved(&self, name: &str) -> bool {
        if let Some((_, state)) = self.ownership.get(name) {
            matches!(state, OwnershipState::Moved | OwnershipState::Dropped)
        } else {
            self.parent.as_ref().map_or(false, |p| p.is_moved(name))
        }
    }

    /// Mark a variable as moved
    pub fn mark_moved(&mut self, name: &str) -> LppoResult<()> {
        if let Some((kind, state)) = self.ownership.get_mut(name) {
            if matches!(state, OwnershipState::Moved | OwnershipState::Dropped) {
                return Err(LppoError::MoveAfterMove {
                    variable: name.to_string(),
                    location: None,
                });
            }
            // Only owned values can be moved
            if !matches!(kind, OwnershipKind::Own) {
                return Err(LppoError::OwnershipError {
                    message: format!("cannot move non-owned value '{}'", name),
                    location: None,
                });
            }
            *state = OwnershipState::Moved;
            Ok(())
        } else {
            Err(LppoError::UnknownVariable {
                name: name.to_string(),
                location: None,
                suggestion: Some("declare the variable before using it".to_string()),
            })
        }
    }

    /// Mark a variable as dropped (freed at end of scope)
    pub fn mark_dropped(&mut self, name: &str) -> LppoResult<()> {
        if let Some((_, state)) = self.ownership.get_mut(name) {
            *state = OwnershipState::Dropped;
            Ok(())
        } else {
            Err(LppoError::UnknownVariable {
                name: name.to_string(),
                location: None,
                suggestion: None,
            })
        }
    }

    /// Check ownership state when accessing a variable
    pub fn check_variable_access(&self, name: &str) -> LppoResult<()> {
        if self.is_moved(name) {
            return Err(LppoError::MoveAfterMove {
                variable: name.to_string(),
                location: None,
            });
        }
        Ok(())
    }

    /// Check if a variable can be read (not mutably borrowed, not moved)
    pub fn can_read(&self, name: &str) -> LppoResult<()> {
        if self.in_unsafe {
            return Ok(());
        }
        self.check_variable_access(name)?;
        if let Some(borrows) = self.borrows.get(name) {
            if borrows.iter().any(|b| matches!(b.kind, BorrowKind::Mut)) {
                return Err(LppoError::BorrowError {
                    message: format!(
                        "cannot read '{}' while it is mutably borrowed",
                        name
                    ),
                    location: None,
                });
            }
        }
        Ok(())
    }

    /// Check if a variable can be written (not borrowed at all, not moved)
    pub fn can_write(&self, name: &str) -> LppoResult<()> {
        if self.in_unsafe {
            return Ok(());
        }
        self.check_variable_access(name)?;
        if let Some(borrows) = self.borrows.get(name) {
            if !borrows.is_empty() {
                return Err(LppoError::BorrowError {
                    message: format!(
                        "cannot assign to '{}' while it is borrowed",
                        name
                    ),
                    location: None,
                });
            }
        }
        Ok(())
    }

    /// Start a borrow of a variable. Enforces Rust's aliasing rules:
    /// - At any time, either ONE mutable borrow OR any number of immutable borrows, not both.
    pub fn borrow_variable(&mut self, name: &str, kind: BorrowKind) -> LppoResult<()> {
        if self.in_unsafe {
            return Ok(());
        }
        self.check_variable_access(name)?;

        let borrows = self.borrows.entry(name.to_string()).or_default();

        match kind {
            BorrowKind::Mut => {
                // Can't mutably borrow if any borrows exist (imm or mut)
                if !borrows.is_empty() {
                    return Err(LppoError::BorrowError {
                        message: format!(
                            "cannot borrow '{}' mutably as it is already borrowed",
                            name
                        ),
                        location: None,
                    });
                }
                borrows.push(BorrowInfo {
                    kind: BorrowKind::Mut,
                    scope_level: self.scope_level,
                });
            }
            BorrowKind::Imm => {
                // Can't immutably borrow if a mutable borrow exists
                if borrows.iter().any(|b| matches!(b.kind, BorrowKind::Mut)) {
                    return Err(LppoError::BorrowError {
                        message: format!(
                            "cannot borrow '{}' immutably as it is mutably borrowed",
                            name
                        ),
                        location: None,
                    });
                }
                borrows.push(BorrowInfo {
                    kind: BorrowKind::Imm,
                    scope_level: self.scope_level,
                });
            }
        }
        Ok(())
    }

    /// End a borrow of a variable (when a reference goes out of scope)
    pub fn end_borrow(&mut self, name: &str) -> LppoResult<()> {
        if self.in_unsafe {
            return Ok(());
        }
        if let Some(borrows) = self.borrows.get_mut(name) {
            borrows.pop();
            if borrows.is_empty() {
                self.borrows.remove(name);
            }
        }
        Ok(())
    }

    /// Set unsafe mode on or off
    pub fn set_unsafe(&mut self, unsafe_mode: bool) {
        self.in_unsafe = unsafe_mode;
    }

    /// Add a procedure signature (builtins have no default values)
    pub fn add_procedure(
        &mut self,
        name: String,
        params: Vec<TypeAnnotation>,
        return_type: TypeAnnotation,
    ) {
        self.procedures.insert(name, (params, vec![], return_type));
    }

    /// Add a procedure signature with default values for trailing parameters.
    pub fn add_procedure_with_defaults(
        &mut self,
        name: String,
        params: Vec<TypeAnnotation>,
        defaults: Vec<Option<Expr>>,
        return_type: TypeAnnotation,
    ) {
        self.procedures.insert(name, (params, defaults, return_type));
    }

    /// Look up a procedure signature
    pub fn get_procedure(&self, name: &str) -> Option<&(Vec<TypeAnnotation>, Vec<Option<Expr>>, TypeAnnotation)> {
        self.procedures.get(name)
    }

    /// Add a struct definition
    pub fn add_struct(&mut self, name: String, def: StructDef) {
        self.structs.insert(name, def);
    }

    /// Add an enum definition
    pub fn add_enum(&mut self, name: String, def: EnumDef) {
        self.enums.insert(name, def);
    }

    /// Add a trait definition
    pub fn add_trait(&mut self, name: String, def: TraitDef) {
        self.traits.insert(name, def);
    }

    /// Add an implementation block
    pub fn add_impl(&mut self, def: ImplBlock) {
        self.impls.push(def);
    }
}

/// Type check a complete program
/// Type-check a program against the global package context.
pub fn typecheck_program(program: &Program) -> LppoResult<()> {
    typecheck_program_with_context(program, &PackageContext::Global)
}

/// Type-check a program, resolving installed Rust package functions against
/// the given package context (global `~/.LPPO/` or project-local
/// `<project>/.lppo/`).
pub fn typecheck_program_with_context(program: &Program, context: &PackageContext) -> LppoResult<()> {
    let mut ctx = TypeContext::new();

    // Register built-in functions
    // I/O functions
    ctx.add_procedure(
        "println".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "print".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "eprintln".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );

    // File I/O functions
    ctx.add_procedure(
        "read_file".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "write_file".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "append_file".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "file_exists".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "delete_file".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );

    // String utility functions
    ctx.add_procedure(
        "str_concat".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "int_to_str".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_to_int".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "str_to_f64".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Float64,
    );
    ctx.add_procedure(
        "str_len".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "str_upper".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_lower".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_trim".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_split".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Str)),
    );
    ctx.add_procedure(
        "strip_num".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "strip_let".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "strip_spec".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_contains".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "str_starts_with".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "str_ends_with".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "str_find".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "str_replace".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_slice".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_repeat".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Int64],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_pad_left".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Int64, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "str_pad_right".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Int64, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );

    // Math utility functions
    ctx.add_procedure(
        "abs".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "min".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "max".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "pow".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );

    // Buffer functions
    ctx.add_procedure(
        "buf_new".to_string(),
        vec![],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "buf_set".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "buf_get".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "buf_append".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "buf_len".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "buf_clear".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "buf_byte".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );

    // Random numbers
    ctx.add_procedure(
        "random".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );

    // Numeric type conversion between Int64 and Float64.
    ctx.add_procedure(
        "int_to_f64".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Float64,
    );
    ctx.add_procedure(
        "f64_to_int".to_string(),
        vec![TypeAnnotation::Float64],
        TypeAnnotation::Int64,
    );

    // Float64 math builtins.
    ctx.add_procedure(
        "abs_f64".to_string(),
        vec![TypeAnnotation::Float64],
        TypeAnnotation::Float64,
    );
    ctx.add_procedure(
        "min_f64".to_string(),
        vec![TypeAnnotation::Float64, TypeAnnotation::Float64],
        TypeAnnotation::Float64,
    );
    ctx.add_procedure(
        "max_f64".to_string(),
        vec![TypeAnnotation::Float64, TypeAnnotation::Float64],
        TypeAnnotation::Float64,
    );
    ctx.add_procedure(
        "pow_f64".to_string(),
        vec![TypeAnnotation::Float64, TypeAnnotation::Float64],
        TypeAnnotation::Float64,
    );

    // Math evaluation / helpers
    ctx.add_procedure(
        "eval".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "sqrt".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "either".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );

    // System commands
    ctx.add_procedure(
        "system".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );

    // OS / environment built-ins
    ctx.add_procedure(
        "env_get".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "env_set".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "env_vars".to_string(),
        vec![],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Str)),
    );
    ctx.add_procedure(
        "proc_exit".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Void,
    );
    ctx.add_procedure(
        "proc_args".to_string(),
        vec![],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Str)),
    );
    ctx.add_procedure(
        "proc_id".to_string(),
        vec![],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "sys_info".to_string(),
        vec![],
        TypeAnnotation::Str,
    );

    // Filesystem path manipulation built-ins
    ctx.add_procedure(
        "path_join".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "path_dirname".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "path_basename".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "path_split".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Str)),
    );
    ctx.add_procedure(
        "path_is_dir".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "path_exists".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Bool,
    );

    // Date/time built-ins
    ctx.add_procedure(
        "time_now".to_string(),
        vec![],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "time_format".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "time_utc".to_string(),
        vec![],
        TypeAnnotation::Str,
    );

    // Cryptography built-ins
    ctx.add_procedure(
        "crypto_sha256".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "crypto_sha512".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "crypto_hmac_sha256".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "crypto_random_bytes".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Str,
    );

    // JSON support
    ctx.add_procedure(
        "json_parse".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "json_stringify".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Str,
    );

    // Collection (Vec / HashMap) built-ins. Vec is backed by Arr<T>; Map<K,V> by Object.
    // Element types are shown as Int64/Str for type-checking; the runtime is dynamic.
    ctx.add_procedure(
        "vec_new".to_string(),
        vec![],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "vec_push".to_string(),
        vec![
            TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "vec_pop".to_string(),
        vec![TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64))],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "vec_get".to_string(),
        vec![
            TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "vec_set".to_string(),
        vec![
            TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "vec_len".to_string(),
        vec![TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64))],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "map_new".to_string(),
        vec![],
        TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        ),
    );
    ctx.add_procedure(
        "map_insert".to_string(),
        vec![
            TypeAnnotation::Map(
                Box::new(TypeAnnotation::Str),
                Box::new(TypeAnnotation::Int64),
            ),
            TypeAnnotation::Str,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        ),
    );
    ctx.add_procedure(
        "map_get".to_string(),
        vec![
            TypeAnnotation::Map(
                Box::new(TypeAnnotation::Str),
                Box::new(TypeAnnotation::Int64),
            ),
            TypeAnnotation::Str,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "map_remove".to_string(),
        vec![
            TypeAnnotation::Map(
                Box::new(TypeAnnotation::Str),
                Box::new(TypeAnnotation::Int64),
            ),
            TypeAnnotation::Str,
        ],
        TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        ),
    );
    ctx.add_procedure(
        "map_len".to_string(),
        vec![TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        )],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "map_keys".to_string(),
        vec![TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        )],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Str)),
    );

    ctx.add_procedure(
        "map_values".to_string(),
        vec![TypeAnnotation::Map(
            Box::new(TypeAnnotation::Str),
            Box::new(TypeAnnotation::Int64),
        )],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    // Sets (insertion-ordered, scalar elements).
    ctx.add_procedure(
        "set_new".to_string(),
        vec![],
        TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "set_insert".to_string(),
        vec![
            TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "set_contains".to_string(),
        vec![
            TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Bool,
    );
    ctx.add_procedure(
        "set_remove".to_string(),
        vec![
            TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Set(Box::new(TypeAnnotation::Int64)),
    );
    ctx.add_procedure(
        "set_len".to_string(),
        vec![TypeAnnotation::Set(Box::new(TypeAnnotation::Int64))],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "set_to_array".to_string(),
        vec![TypeAnnotation::Set(Box::new(TypeAnnotation::Int64))],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    // Tuple / enum / struct accessors.
    ctx.add_procedure("tuple_new".to_string(), vec![], TypeAnnotation::Tuple(vec![]));
    ctx.add_procedure(
        "tuple_get".to_string(),
        vec![TypeAnnotation::Tuple(vec![]), TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "enum_tag".to_string(),
        vec![TypeAnnotation::Custom("Enum".to_string())],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "enum_variant".to_string(),
        vec![TypeAnnotation::Custom("Enum".to_string())],
        TypeAnnotation::Str,
    );
    ctx.add_procedure(
        "enum_get".to_string(),
        vec![TypeAnnotation::Custom("Enum".to_string()), TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "struct_field".to_string(),
        vec![
            TypeAnnotation::Custom("Struct".to_string()),
            TypeAnnotation::Str,
        ],
        TypeAnnotation::Int64,
    );

    // Memory pool built-ins.
    ctx.add_procedure(
        "pool_alloc".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "pool_free".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Void,
    );
    ctx.add_procedure("pool_used".to_string(), vec![], TypeAnnotation::Int64);

    // SIMD built-ins (operate on arrays of integers).
    let int_arr = TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64));
    ctx.add_procedure(
        "simd_add".to_string(),
        vec![int_arr.clone(), int_arr.clone()],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_sub".to_string(),
        vec![int_arr.clone(), int_arr.clone()],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_mul".to_string(),
        vec![int_arr.clone(), int_arr.clone()],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_div".to_string(),
        vec![int_arr.clone(), int_arr.clone()],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_splat".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_extract".to_string(),
        vec![int_arr.clone(), TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "simd_insert".to_string(),
        vec![int_arr.clone(), TypeAnnotation::Int64, TypeAnnotation::Int64],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_shuffle".to_string(),
        vec![int_arr.clone(), int_arr.clone()],
        int_arr.clone(),
    );
    ctx.add_procedure(
        "simd_reduce".to_string(),
        vec![int_arr.clone(), TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );

    // Direct memory addressing and pointers.
    ctx.add_procedure("addr_of".to_string(), vec![TypeAnnotation::Str], TypeAnnotation::Int64);
    ctx.add_procedure(
        "ptr_read".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "ptr_write".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Void,
    );
    ctx.add_procedure(
        "ptr_offset".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );

    // Volatile memory operations.
    ctx.add_procedure(
        "volatile_read".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "volatile_write".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Void,
    );

    // Inline assembly.
    ctx.add_procedure(
        "inline_asm".to_string(),
        vec![TypeAnnotation::Str, int_arr.clone()],
        TypeAnnotation::Int64,
    );

    // ANSI colors
    ctx.add_procedure(
        "color".to_string(),
        vec![TypeAnnotation::Str, TypeAnnotation::Str],
        TypeAnnotation::Str,
    );

    // Terminal user interface (TUI) built-ins.
    ctx.add_procedure("tui_init".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_end".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_clear".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure(
        "tui_move".to_string(),
        vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_put".to_string(),
        vec![
            TypeAnnotation::Str,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_puts".to_string(),
        vec![
            TypeAnnotation::Str,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Str,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_cls".to_string(),
        vec![
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_box".to_string(),
        vec![
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Str,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_label".to_string(),
        vec![
            TypeAnnotation::Str,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_title".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_fg".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_bg".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_bold".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_underline".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_reverse".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_style".to_string(),
        vec![TypeAnnotation::Str],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure("tui_reset".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_hide_cursor".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_show_cursor".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_refresh".to_string(), vec![], TypeAnnotation::Int64);
    // Shading language: run a bundled `.x2d` shader through the CPU backend.
    ctx.add_procedure("x2d_run".to_string(), vec![TypeAnnotation::Str], TypeAnnotation::Void);
    ctx.add_procedure(
        "tui_input".to_string(),
        vec![
            TypeAnnotation::Str,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Str,
    );
    ctx.add_procedure("tui_getch".to_string(), vec![], TypeAnnotation::Str);
    ctx.add_procedure("tui_poll".to_string(), vec![], TypeAnnotation::Str);
    ctx.add_procedure(
        "tui_progress".to_string(),
        vec![
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_size".to_string(),
        vec![],
        TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
    );
    // Text attributes.
    ctx.add_procedure("tui_dim".to_string(), vec![TypeAnnotation::Int64], TypeAnnotation::Int64);
    ctx.add_procedure(
        "tui_italic".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_blink".to_string(),
        vec![TypeAnnotation::Int64],
        TypeAnnotation::Int64,
    );
    // Truecolor / 256-color foreground and background.
    ctx.add_procedure(
        "tui_rgb".to_string(),
        vec![
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure(
        "tui_rgb_bg".to_string(),
        vec![
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
            TypeAnnotation::Int64,
        ],
        TypeAnnotation::Int64,
    );
    ctx.add_procedure("tui_256".to_string(), vec![TypeAnnotation::Int64], TypeAnnotation::Int64);
    // Cursor save / restore and line clearing.
    ctx.add_procedure("tui_save_cursor".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_restore_cursor".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("tui_clear_line".to_string(), vec![], TypeAnnotation::Int64);
    // Clock / time built-ins.
    ctx.add_procedure("clock_ns".to_string(), vec![], TypeAnnotation::Int64);
    ctx.add_procedure("time_ns".to_string(), vec![], TypeAnnotation::Int64);
    // Native floating-point math built-ins.
    ctx.add_procedure("sqrt_f32".to_string(), vec![TypeAnnotation::Float32], TypeAnnotation::Float32);
    ctx.add_procedure("sqrt_f64".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Float64);
    ctx.add_procedure("floor".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Float64);
    ctx.add_procedure("ceil".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Float64);
    ctx.add_procedure("round".to_string(), vec![TypeAnnotation::Float64, TypeAnnotation::Int64], TypeAnnotation::Float64);
    ctx.add_procedure("sigfigs".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Int64);
    ctx.add_procedure("sin".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Float64);
    ctx.add_procedure("cos".to_string(), vec![TypeAnnotation::Float64], TypeAnnotation::Float64);
    ctx.add_procedure("fma".to_string(), vec![TypeAnnotation::Float64, TypeAnnotation::Float64, TypeAnnotation::Float64], TypeAnnotation::Float64);

    // Ring-0 (kernel privilege) built-ins. Only available when the source file
    // declares `ring 0;` as its first directive. These interact with ring-0
    // resources (port I/O, MSRs, CPUID, CLI/STI, HLT) and are rejected by the
    // type checker unless `ring 0` is declared.
    if program.ring0 {
        // Port I/O
        ctx.add_procedure(
            "outb".to_string(),
            vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
            TypeAnnotation::Void,
        );
        ctx.add_procedure(
            "outw".to_string(),
            vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
            TypeAnnotation::Void,
        );
        ctx.add_procedure(
            "outl".to_string(),
            vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
            TypeAnnotation::Void,
        );
        ctx.add_procedure(
            "inb".to_string(),
            vec![TypeAnnotation::Int64],
            TypeAnnotation::Int64,
        );
        ctx.add_procedure(
            "inw".to_string(),
            vec![TypeAnnotation::Int64],
            TypeAnnotation::Int64,
        );
        ctx.add_procedure(
            "inl".to_string(),
            vec![TypeAnnotation::Int64],
            TypeAnnotation::Int64,
        );
        // Model-specific registers
        ctx.add_procedure(
            "rdmsr".to_string(),
            vec![TypeAnnotation::Int64],
            TypeAnnotation::Int64,
        );
        ctx.add_procedure(
            "wrmsr".to_string(),
            vec![TypeAnnotation::Int64, TypeAnnotation::Int64],
            TypeAnnotation::Void,
        );
        // CPUID
        ctx.add_procedure(
            "cpuid".to_string(),
            vec![TypeAnnotation::Int64],
            TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64)),
        );
        // Interrupt control
        ctx.add_procedure("cli".to_string(), vec![], TypeAnnotation::Void);
        ctx.add_procedure("sti".to_string(), vec![], TypeAnnotation::Void);
        // Halt
        ctx.add_procedure("hlt".to_string(), vec![], TypeAnnotation::Void);
    }

    // Register functions exposed by installed Rust packages (e.g. LPPX2D,
    // LPPX3D) so `use <Package>;` followed by calls to those functions
    // type-checks against their declared signatures.
    NativeRegistry::register_in_type_context_with(&mut ctx, context)?;

    // First pass: register all procedures, structs, and enums
    for proc in &program.procedures {
        let type_param_names: HashSet<String> = proc.generic_params.iter().cloned().collect();
        let param_types: Vec<TypeAnnotation> = proc.params.iter().map(|p| {
            ctx.resolve_type_param_with_names(p.typ.clone(), &type_param_names)
        }).collect();
        let defaults: Vec<Option<Expr>> = proc.params.iter().map(|p| p.default.clone()).collect();
        let return_type = ctx.resolve_type_param_with_names(proc.return_type.clone(), &type_param_names);
        ctx.add_procedure_with_defaults(proc.name.clone(), param_types, defaults, return_type);
    }

    for module in &program.modules {
        for proc in &module.procedures {
            let qualified_name = format!("{}::{}", module.name, proc.name);
            let type_param_names: HashSet<String> = proc.generic_params.iter().cloned().collect();
            let param_types: Vec<TypeAnnotation> = proc.params.iter().map(|p| {
                ctx.resolve_type_param_with_names(p.typ.clone(), &type_param_names)
            }).collect();
            let defaults: Vec<Option<Expr>> = proc.params.iter().map(|p| p.default.clone()).collect();
            let return_type = ctx.resolve_type_param_with_names(proc.return_type.clone(), &type_param_names);
            ctx.add_procedure_with_defaults(qualified_name, param_types, defaults, return_type);
        }
    }

    for struct_def in &program.structs {
        let type_param_names: HashSet<String> = struct_def.generic_params.iter().cloned().collect();
        let mut resolved = struct_def.clone();
        resolved.fields = struct_def
            .fields
            .iter()
            .map(|f| crate::ast::StructField {
                name: f.name.clone(),
                typ: ctx.resolve_type_param_with_names(f.typ.clone(), &type_param_names),
                is_public: f.is_public,
            })
            .collect();
        ctx.add_struct(struct_def.name.clone(), resolved);
    }

    for enum_def in &program.enums {
        let type_param_names: HashSet<String> = enum_def.generic_params.iter().cloned().collect();
        let mut resolved = enum_def.clone();
        resolved.variants = enum_def
            .variants
            .iter()
            .map(|v| crate::ast::EnumVariant {
                name: v.name.clone(),
                fields: v
                    .fields
                    .iter()
                    .map(|ft| ctx.resolve_type_param_with_names(ft.clone(), &type_param_names))
                    .collect(),
            })
            .collect();
        ctx.add_enum(enum_def.name.clone(), resolved);
    }

    // Register trait definitions
    for trait_def in &program.traits {
        ctx.add_trait(trait_def.name.clone(), trait_def.clone());
    }

    // Register implementation blocks and validate trait impls
    for impl_block in &program.impls {
        if let Some(trait_name) = &impl_block.trait_name {
            // Trait impl: validate that all trait methods are implemented
            if let Some(trait_def) = ctx.traits.get(trait_name) {
                for trait_method in &trait_def.methods {
                    let has_impl = impl_block.methods.iter().any(|m| {
                        m.name == trait_method.name
                            && m.params.len() == trait_method.params.len()
                    });
                    if !has_impl {
                        return Err(LppoError::type_error(format!(
                            "impl for trait '{}' on type '{}' is missing method '{}'",
                            trait_name, impl_block.type_name, trait_method.name
                        )));
                    }
                }
            }
        }
        ctx.add_impl(impl_block.clone());
    }

    // Register compile-time constants (global scope) so they are visible inside
    // procedure bodies, and validate each constant's value type against its
    // declared type.
    for decl in &program.const_decls {
        if let Statement::ConstDecl { name, typ, value } = decl {
            let value_type = typecheck_expr(value, &mut ctx)?;
            if !types_compatible(typ, &value_type) {
                return Err(LppoError::TypeError {
                    message: format!(
                        "constant '{}' declared as {:?} but assigned {:?}",
                        name, typ, value_type
                    ),
                    expected: Some(format!("{:?}", typ)),
                    found: Some(format!("{:?}", value_type)),
                    location: None,
                    suggestion: Some(
                        "ensure the constant value type matches the declared type".to_string(),
                    ),
                });
            }
            ctx.add_variable(name.clone(), typ.clone());
            ctx.add_constant(name.clone(), typ.clone(), value.clone());
        }
    }

    // Second pass: type check all procedure bodies
    for proc in &program.procedures {
        typecheck_procedure(proc, &mut ctx)?;
    }

    for module in &program.modules {
        for proc in &module.procedures {
            typecheck_procedure(proc, &mut ctx)?;
        }
    }

    Ok(())
}

/// Type check a procedure
fn typecheck_procedure(proc: &Procedure, ctx: &mut TypeContext) -> LppoResult<()> {
    // Create child context for procedure scope
    let mut proc_ctx = ctx.child();

    // Register generic type parameters so `Custom("T")` type annotations are
    // recognized as type parameter placeholders rather than struct types.
    for gp in &proc.generic_params {
        proc_ctx.add_type_param(gp.clone());
    }

    // Add parameters to scope, resolving type parameter references.
    for param in &proc.params {
        let resolved_typ = proc_ctx.resolve_type_param(param.typ.clone());
        proc_ctx.add_variable(param.name.clone(), resolved_typ);
    }

    // Type check all statements
    let mut return_type: Option<TypeAnnotation> = None;
    for stmt in &proc.statements {
        if let Some(ret_type) = typecheck_statement(stmt, &mut proc_ctx)? {
            return_type = Some(ret_type);
        }
    }

    // Verify return type matches declaration
    if proc.return_type != TypeAnnotation::Void {
        if let Some(ret_type) = return_type {
            if !types_compatible(&proc.return_type, &ret_type) {
                return Err(LppoError::TypeError {
                    message: format!(
                        "procedure '{}' declared to return {:?} but returns {:?}",
                        proc.name, proc.return_type, ret_type
                    ),
                    expected: Some(format!("{:?}", proc.return_type)),
                    found: Some(format!("{:?}", ret_type)),
                    location: None,
                    suggestion: Some(
                        "ensure all return statements match the declared return type".to_string(),
                    ),
                });
            }
        }
    }

    Ok(())
}

/// Type check a statement, returning the type if it's a return statement
fn typecheck_statement(
    stmt: &Statement,
    ctx: &mut TypeContext,
) -> LppoResult<Option<TypeAnnotation>> {
    match stmt {
        Statement::Let {
            name,
            typ,
            expr,
            ownership,
            ..
        } => {
            let expr_type = typecheck_expr(expr, ctx)?;
            let float_literal_narrowing = matches!(expr, Expr::Float(_))
                && matches!(typ.normalized(), TypeAnnotation::Float32);
            // A `Vector`-typed variable initialized with an array literal is
            // coerced to a vector: check element type and lane count match.
            let vector_array_coerced =
                is_vector_type(typ) && matches!(expr, Expr::Array(_));
            if vector_array_coerced {
                if let Expr::Array(elements) = expr {
                    let (elem, lanes) =
                        vector_elem_and_lanes(typ).ok_or_else(|| {
                            LppoError::type_error(format!(
                                "variable '{}' declared as {:?} but is not a vector",
                                name, typ
                            ))
                        })?;
                    if elements.len() != lanes {
                        return Err(LppoError::TypeError {
                            message: format!(
                                "variable '{}' declared as {:?} but array literal has {} elements",
                                name, typ, elements.len()
                            ),
                            expected: Some(format!("{} elements", lanes)),
                            found: Some(format!("{} elements", elements.len())),
                            location: None,
                            suggestion: None,
                        });
                    }
                    for element in elements {
                        let element_type = typecheck_expr(element, ctx)?;
                        if !types_compatible(&elem, &element_type) {
                            return Err(LppoError::TypeError {
                                message: format!(
                                    "array element type {:?} is not compatible with vector element type {:?}",
                                    element_type, elem
                                ),
                                expected: Some(format!("{:?}", elem)),
                                found: Some(format!("{:?}", element_type)),
                                location: None,
                                suggestion: None,
                            });
                        }
                    }
                }
            } else if !is_polymorphic_collection_call(expr)
                && !float_literal_narrowing
                && !types_compatible(typ, &expr_type)
            {
                return Err(LppoError::TypeError {
                    message: format!(
                        "variable '{}' declared as {:?} but assigned {:?}",
                        name, typ, expr_type
                    ),
                    expected: Some(format!("{:?}", typ)),
                    found: Some(format!("{:?}", expr_type)),
                    location: None,
                    suggestion: Some(
                        "ensure the expression type matches the variable type".to_string(),
                    ),
                });
            }
            ctx.add_variable_with_ownership(name.clone(), typ.clone(), ownership.clone());
            Ok(None)
        }

        Statement::Assignment { target, op, value } => {
            ctx.can_write(target)?;
            let var_type = ctx
                .get_variable(target)
                .cloned()
                .ok_or_else(|| LppoError::UnknownVariable {
                    name: target.clone(),
                    location: None,
                    suggestion: Some("declare the variable before assigning to it".to_string()),
                })?;
            let value_type = typecheck_expr(value, ctx)?;

            let result_type = match op {
                AssignmentOp::Assign => value_type.clone(),
                op => compound_op_result_type(op, &var_type, &value_type)?,
            };

            if !types_compatible(&var_type, &result_type) {
                return Err(LppoError::TypeError {
                    message: format!(
                        "cannot assign {:?} to variable '{}' of type {:?}",
                        result_type, target, var_type
                    ),
                    expected: Some(format!("{:?}", var_type)),
                    found: Some(format!("{:?}", result_type)),
                    location: None,
                    suggestion: None,
                });
            }
            Ok(None)
        }

        Statement::Return(Some(expr)) => {
            let ret_type = typecheck_expr(expr, ctx)?;
            Ok(Some(ret_type))
        }

        Statement::Return(None) => Ok(Some(TypeAnnotation::Void)),

        Statement::If {
            cond,
            then_branch,
            elifs,
            else_branch,
        } => {
            let cond_type = typecheck_expr(cond, ctx)?;
            if !types_compatible(&TypeAnnotation::Bool, &cond_type) {
                return Err(LppoError::TypeError {
                    message: "if condition must be a boolean".to_string(),
                    expected: Some("Bool".to_string()),
                    found: Some(format!("{:?}", cond_type)),
                    location: None,
                    suggestion: Some(
                        "use a comparison operator like ==, !=, <, >, etc.".to_string(),
                    ),
                });
            }

            // Type check branches in child scopes with proper borrow tracking
            let mut branch_ctx = ctx.child();
            branch_ctx.enter_scope();
            for stmt in then_branch {
                typecheck_statement(stmt, &mut branch_ctx)?;
            }
            branch_ctx.exit_scope();

            for (elif_cond, elif_stmts) in elifs {
                let elif_cond_type = typecheck_expr(elif_cond, ctx)?;
                if !types_compatible(&TypeAnnotation::Bool, &elif_cond_type) {
                    return Err(LppoError::TypeError {
                        message: "elif condition must be a boolean".to_string(),
                        expected: Some("Bool".to_string()),
                        found: Some(format!("{:?}", elif_cond_type)),
                        location: None,
                        suggestion: None,
                    });
                }
                let mut elif_ctx = ctx.child();
                elif_ctx.enter_scope();
                for stmt in elif_stmts {
                    typecheck_statement(stmt, &mut elif_ctx)?;
                }
                elif_ctx.exit_scope();
            }

            if let Some(else_stmts) = else_branch {
                let mut else_ctx = ctx.child();
                else_ctx.enter_scope();
                for stmt in else_stmts {
                    typecheck_statement(stmt, &mut else_ctx)?;
                }
                else_ctx.exit_scope();
            }

            Ok(None)
        }

        Statement::While { cond, body, hints: _ } => {
            let cond_type = typecheck_expr(cond, ctx)?;
            if !types_compatible(&TypeAnnotation::Bool, &cond_type) {
                return Err(LppoError::TypeError {
                    message: "while condition must be a boolean".to_string(),
                    expected: Some("Bool".to_string()),
                    found: Some(format!("{:?}", cond_type)),
                    location: None,
                    suggestion: None,
                });
            }

            let mut loop_ctx = ctx.child();
            loop_ctx.enter_scope();
            for stmt in body {
                typecheck_statement(stmt, &mut loop_ctx)?;
            }
            loop_ctx.exit_scope();
            Ok(None)
        }

        Statement::For {
            var,
            typ,
            iterable,
            body,
            hints: _,
        } => {
            let iter_type = typecheck_expr(iterable, ctx)?;

            // Validate iterable is an array
            match &iter_type {
                TypeAnnotation::Arr(elem_type) => {
                    if !types_compatible(typ, elem_type) {
                        return Err(LppoError::TypeError {
                            message: format!(
                                "loop variable '{}' declared as {:?} but array contains {:?}",
                                var, typ, elem_type
                            ),
                            expected: Some(format!("{:?}", typ)),
                            found: Some(format!("{:?}", elem_type)),
                            location: None,
                            suggestion: Some(
                                "ensure loop variable type matches array element type".to_string(),
                            ),
                        });
                    }
                }
                _ => {
                    return Err(LppoError::TypeError {
                        message: format!("cannot iterate over {:?}, expected array", iter_type),
                        expected: Some("Arr<T>".to_string()),
                        found: Some(format!("{:?}", iter_type)),
                        location: None,
                        suggestion: None,
                    });
                }
            }

            let mut loop_ctx = ctx.child();
            loop_ctx.enter_scope();
            loop_ctx.add_variable_with_ownership(var.clone(), typ.clone(), OwnershipKind::Own);
            for stmt in body {
                typecheck_statement(stmt, &mut loop_ctx)?;
            }
            loop_ctx.exit_scope();
            Ok(None)
        }

        Statement::ParallelFor {
            var,
            start,
            end,
            body,
        } => {
            let start_type = typecheck_expr(start, ctx)?;
            let end_type = typecheck_expr(end, ctx)?;
            if !types_compatible(&TypeAnnotation::Int64, &start_type)
                || !types_compatible(&TypeAnnotation::Int64, &end_type)
            {
                return Err(LppoError::TypeError {
                    message: format!(
                        "parallel_for bounds must be Int64, got {:?} and {:?}",
                        start_type, end_type
                    ),
                    expected: Some("Int64".to_string()),
                    found: Some(format!("{:?} and {:?}", start_type, end_type)),
                    location: None,
                    suggestion: None,
                });
            }
            let mut loop_ctx = ctx.child();
            loop_ctx.enter_scope();
            loop_ctx.add_variable_with_ownership(
                var.clone(),
                TypeAnnotation::Int64,
                OwnershipKind::Own,
            );
            for stmt in body {
                typecheck_statement(stmt, &mut loop_ctx)?;
            }
            loop_ctx.exit_scope();
            Ok(None)
        }

        Statement::Call(qualified_name, args) => {
            let proc_name = qualified_name_to_string(qualified_name);
            let (param_types, defaults, _) = ctx
                .get_procedure(&proc_name)
                .ok_or_else(|| LppoError::UnknownProcedure {
                    name: proc_name.clone(),
                    location: None,
                    suggestion: Some(
                        "check that the procedure is defined and spelled correctly".to_string(),
                    ),
                })?
                .clone();

            if args.len() != param_types.len() {
                // Default parameters allow omitting trailing arguments, but every
                // omitted argument must have a default value.
                if args.len() > param_types.len() {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "procedure '{}' expects at most {} arguments but got {}",
                            proc_name,
                            param_types.len(),
                            args.len()
                        ),
                        expected: Some(format!("at most {} arguments", param_types.len())),
                        found: Some(format!("{} arguments", args.len())),
                        location: None,
                        suggestion: None,
                    });
                }
                // Check that all omitted trailing parameters have defaults.
                for (i, (_ty, default)) in param_types
                    .iter()
                    .zip(defaults.iter())
                    .enumerate()
                    .skip(args.len())
                {
                    if default.is_none() {
                        return Err(LppoError::TypeError {
                            message: format!(
                                "missing argument {} to '{}' and no default value",
                                i + 1,
                                proc_name
                            ),
                            expected: Some(format!("argument {}", i + 1)),
                            found: None,
                            location: None,
                            suggestion: None,
                        });
                    }
                }
            }

            // Type-check only the supplied arguments; defaults are checked at
            // procedure definition time.
            for (i, (arg, expected_type)) in args.iter().zip(param_types.iter()).enumerate() {
                let arg_type = typecheck_expr(arg, ctx)?;
                if !types_compatible(expected_type, &arg_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "argument {} to '{}' has type {:?} but {:?} expected",
                            i + 1,
                            proc_name,
                            arg_type,
                            expected_type
                        ),
                        expected: Some(format!("{:?}", expected_type)),
                        found: Some(format!("{:?}", arg_type)),
                        location: None,
                        suggestion: None,
                    });
                }
            }
            Ok(None)
        }

        Statement::Emit(exprs) => {
            for expr in exprs {
                typecheck_expr(expr, ctx)?;
            }
            Ok(None)
        }

        Statement::Parallel(exprs) => {
            for expr in exprs {
                typecheck_expr(expr, ctx)?;
            }
            Ok(None)
        }

        Statement::Input { var, typ, .. } => {
            ctx.add_variable(var.clone(), typ.clone());
            Ok(None)
        }

        Statement::Loop { body, hints: _ } => {
            // Enter a new scope for the loop body
            ctx.enter_scope();
            for stmt in body {
                typecheck_statement(stmt, &mut *ctx)?;
            }
            ctx.exit_scope();
            Ok(None)
        }

        Statement::ConstDecl { name, typ, value } => {
            let value_type = typecheck_expr(value, ctx)?;
            if !types_compatible(typ, &value_type) {
                return Err(LppoError::TypeError {
                    message: format!(
                        "constant '{}' declared as {:?} but assigned {:?}",
                        name, typ, value_type
                    ),
                    expected: Some(format!("{:?}", typ)),
                    found: Some(format!("{:?}", value_type)),
                    location: None,
                    suggestion: None,
                });
            }
            // Compile-time constants are evaluated and substituted at codegen time.
            ctx.add_constant(name.clone(), typ.clone(), value.clone());
            // Also expose as a variable so references resolve by name in scope.
            ctx.add_variable(name.clone(), typ.clone());
            Ok(None)
        }

        Statement::Scope { body, .. } => {
            // Enter a new scope for the block body
            ctx.enter_scope();
            for stmt in body {
                typecheck_statement(stmt, &mut *ctx)?;
            }
            ctx.exit_scope();
            Ok(None)
        }

        Statement::Unsafe { body } => {
            // Inside unsafe blocks, borrow checker is bypassed
            ctx.set_unsafe(true);
            for stmt in body {
                typecheck_statement(stmt, &mut *ctx)?;
            }
            ctx.set_unsafe(false);
            Ok(None)
        }

        Statement::MemBlock { body } => {
            // Raw machine memory access bypasses borrow checking
            ctx.set_unsafe(true);
            for stmt in body {
                typecheck_statement(stmt, &mut *ctx)?;
            }
            ctx.set_unsafe(false);
            Ok(None)
        }

        Statement::Break | Statement::Continue => Ok(None),

        Statement::ExprStatement(expr) => {
            typecheck_expr(expr, ctx)?;
            Ok(None)
        }

        Statement::IndexedAssignment {
            target,
            index,
            value,
        } => {
            // Indexed assignment target must be a variable so the runtime can
            // rebind it (clone-and-replace semantics).
            if !matches!(target.as_ref(), crate::ast::Expr::Var(_)) {
                return Err(LppoError::TypeError {
                    message: "indexed assignment target must be a variable".to_string(),
                    expected: Some("variable".to_string()),
                    found: Some(format!("{:?}", target)),
                    location: None,
                    suggestion: None,
                });
            }
            let target_type = typecheck_expr(target, ctx)?;
            let index_type = typecheck_expr(index, ctx)?;
            let value_type = typecheck_expr(value, ctx)?;

            match &target_type {
                TypeAnnotation::Arr(elem_type) => {
                    if !types_compatible(&TypeAnnotation::Int64, &index_type) {
                        return Err(LppoError::TypeError {
                            message: "array index must be Int64".to_string(),
                            expected: Some("Int64".to_string()),
                            found: Some(format!("{:?}", index_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    if !types_compatible(elem_type, &value_type) {
                        return Err(LppoError::TypeError {
                            message: format!(
                                "cannot assign {:?} to array of {:?}",
                                value_type, elem_type
                            ),
                            expected: Some(format!("{:?}", elem_type)),
                            found: Some(format!("{:?}", value_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                }
                _ => {
                    return Err(LppoError::TypeError {
                        message: format!("cannot index into {:?}", target_type),
                        expected: Some("Arr<T>".to_string()),
                        found: Some(format!("{:?}", target_type)),
                        location: None,
                        suggestion: None,
                    });
                }
            }
            Ok(None)
        }

        Statement::Move { source, target } => {
            // Can't move a borrowed variable
            ctx.can_read(source)?;
            ctx.mark_moved(source)?;
            let src_type = ctx
                .get_variable(source)
                .ok_or_else(|| LppoError::UnknownVariable {
                    name: source.clone(),
                    location: None,
                    suggestion: None,
                })?
                .clone();
            ctx.add_variable_with_ownership(target.clone(), src_type, OwnershipKind::Own);
            Ok(None)
        }

        Statement::Copy { source, target } => {
            ctx.can_read(source)?;
            let src_type = ctx
                .get_variable(source)
                .ok_or_else(|| LppoError::UnknownVariable {
                    name: source.clone(),
                    location: None,
                    suggestion: None,
                })?
                .clone();
            ctx.add_variable_with_ownership(target.clone(), src_type, OwnershipKind::Own);
            Ok(None)
        }

        Statement::Alloc {
            var,
            typ,
            location,
            size,
        } => {
            typecheck_expr(size, ctx)?;
            // Heap-allocated variables need explicit deallocation
            if matches!(location, crate::ast::MemoryLocation::Heap) {
                ctx.mark_heap_allocated(var.clone());
            }
            ctx.add_variable_with_ownership(var.clone(), typ.clone(), OwnershipKind::Own);
            Ok(None)
        }

        Statement::Dealloc(var) => {
            ctx.can_write(var)?;
            ctx.mark_dropped(var)?;
            Ok(None)
        }

        Statement::Throw { message } => {
            typecheck_expr(message, ctx)?;
            Ok(None)
        }

        Statement::Try {
            try_block,
            catch,
            finally,
        } => {
            // Type check the try block in a child scope
            let mut try_ctx = ctx.child();
            try_ctx.enter_scope();
            for stmt in try_block {
                typecheck_statement(stmt, &mut try_ctx)?;
            }
            try_ctx.exit_scope();

            // Type check the catch block body in a child scope
            if let Some(catch) = catch {
                let mut catch_ctx = ctx.child();
                catch_ctx.enter_scope();
                if let Some(var) = &catch.variable {
                    // The caught error is exposed as a string
                    catch_ctx.add_variable(var.clone(), TypeAnnotation::Str);
                }
                for stmt in &catch.body {
                    typecheck_statement(stmt, &mut catch_ctx)?;
                }
                catch_ctx.exit_scope();
            }

            // Type check the finally block
            if let Some(finally_block) = finally {
                let mut finally_ctx = ctx.child();
                finally_ctx.enter_scope();
                for stmt in finally_block {
                    typecheck_statement(stmt, &mut finally_ctx)?;
                }
                finally_ctx.exit_scope();
            }

            Ok(None)
        }

        // For now, treat these as no-ops in type checking
        Statement::Match { .. }
        | Statement::Pause { .. }
        | Statement::Spawn { .. } => Ok(None),

        Statement::StructInit { name, typ, fields } => {
            let struct_def = ctx
                .structs
                .get(name)
                .cloned()
                .ok_or_else(|| LppoError::type_error(format!("unknown struct '{}'", name)))?;
            let expected = typ.clone();
            for (field_name, expr) in fields {
                let field_def = struct_def
                    .fields
                    .iter()
                    .find(|f| f.name == *field_name)
                    .ok_or_else(|| {
                        LppoError::type_error(format!(
                            "struct '{}' has no field '{}'",
                            name, field_name
                        ))
                    })?;
                let expr_type = typecheck_expr(expr, ctx)?;
                if !types_compatible(&field_def.typ, &expr_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "field '{}' of struct '{}' expects {:?} but got {:?}",
                            field_name, name, field_def.typ, expr_type
                        ),
                        expected: Some(format!("{:?}", field_def.typ)),
                        found: Some(format!("{:?}", expr_type)),
                        location: None,
                        suggestion: None,
                    });
                }
            }
            if !types_compatible(&expected, &TypeAnnotation::Custom(name.clone())) {
                return Err(LppoError::TypeError {
                    message: format!("struct initialization type mismatch for '{}'", name),
                    expected: Some(format!("{:?}", expected)),
                    found: Some(format!("{:?}", TypeAnnotation::Custom(name.clone()))),
                    location: None,
                    suggestion: None,
                });
            }
            Ok(None)
        }
    }
}

/// Type check an expression and return its type
fn typecheck_expr(expr: &Expr, ctx: &mut TypeContext) -> LppoResult<TypeAnnotation> {
    match expr {
        Expr::Int(_) => Ok(TypeAnnotation::Int64),
        Expr::Decimal(_) => Ok(TypeAnnotation::Decimal),
        Expr::Bool(_) => Ok(TypeAnnotation::Bool),
        Expr::Str(_) => Ok(TypeAnnotation::Str),
        Expr::Float(_) => Ok(TypeAnnotation::Float64),

        Expr::Var(name) => {
            // Check ownership state before access (read access = can_read)
            ctx.can_read(name)?;
            ctx.get_variable(name)
                .cloned()
                .ok_or_else(|| LppoError::UnknownVariable {
                    name: name.clone(),
                    location: None,
                    suggestion: Some("declare the variable or constant before using it".to_string()),
                })
        }

        /// Compile-time constant reference: resolves to the constant's declared type.
        Expr::ConstRef(name) => {
            ctx.get_constant(name)
                .map(|(typ, _)| typ.clone())
                .ok_or_else(|| LppoError::UnknownVariable {
                    name: name.clone(),
                    location: None,
                    suggestion: Some("declare the constant before using it".to_string()),
                })
        }

        Expr::Ref {
            target,
            is_mut,
            lifetime,
        } => {
            // Create a borrow of the target variable
            match target.as_ref() {
                Expr::Var(name) => {
                    let kind = if *is_mut {
                        BorrowKind::Mut
                    } else {
                        BorrowKind::Imm
                    };
                    ctx.borrow_variable(name, kind)?;
                    let target_type = ctx
                        .get_variable(name)
                        .cloned()
                        .ok_or_else(|| LppoError::UnknownVariable {
                            name: name.clone(),
                            location: None,
                            suggestion: None,
                        })?;
                    Ok(TypeAnnotation::Ref(Box::new(target_type), lifetime.clone()))
                }
                _ => Err(LppoError::type_error(
                    "can only take a reference to a variable".to_string(),
                )),
            }
        }

        Expr::Deref(operand) => {
            // Dereference: the operand must evaluate to a Ref type
            let operand_type = typecheck_expr(operand, ctx)?;
            match operand_type {
                TypeAnnotation::Ref(inner, _) => Ok(*inner),
                _ => Err(LppoError::type_error(format!(
                    "cannot dereference type {:?}, expected a reference",
                    operand_type
                ))),
            }
        }

        Expr::MemRead(_addr) => Ok(TypeAnnotation::Int64),

        Expr::MemWrite { addr, value } => {
            typecheck_expr(addr, ctx)?;
            typecheck_expr(value, ctx)?;
            Ok(TypeAnnotation::Int64)
        }

        Expr::Array(elements) => {
            if elements.is_empty() {
                // Empty array - can't infer type
                return Ok(TypeAnnotation::Arr(Box::new(TypeAnnotation::Void)));
            }

            let first_type = typecheck_expr(&elements[0], ctx)?;
            for elem in &elements[1..] {
                let elem_type = typecheck_expr(elem, ctx)?;
                if !types_compatible(&first_type, &elem_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "array elements have inconsistent types: {:?} and {:?}",
                            first_type, elem_type
                        ),
                        expected: Some(format!("{:?}", first_type)),
                        found: Some(format!("{:?}", elem_type)),
                        location: None,
                        suggestion: Some(
                            "ensure all array elements have the same type".to_string(),
                        ),
                    });
                }
            }
            Ok(TypeAnnotation::Arr(Box::new(first_type)))
        }

        Expr::Vector(elements) => {
            if elements.is_empty() {
                return Err(LppoError::type_error(
                    "vector literal must have at least one element".to_string(),
                ));
            }
            let first_type = typecheck_expr(&elements[0], ctx)?;
            if !is_vector_elem_type(&first_type) {
                return Err(LppoError::type_error(format!(
                    "vector element type must be numeric, got {:?}",
                    first_type
                )));
            }
            for elem in &elements[1..] {
                let elem_type = typecheck_expr(elem, ctx)?;
                if !types_compatible(&first_type, &elem_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "vector elements have inconsistent types: {:?} and {:?}",
                            first_type, elem_type
                        ),
                        expected: Some(format!("{:?}", first_type)),
                        found: Some(format!("{:?}", elem_type)),
                        location: None,
                        suggestion: Some(
                            "ensure all vector elements have the same numeric type".to_string(),
                        ),
                    });
                }
            }
            Ok(TypeAnnotation::Vector {
                elem: Box::new(first_type),
                lanes: elements.len(),
            })
        }

        Expr::Range { .. } => Ok(TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64))),

        Expr::Index { target, index } => {
            if let TypeAnnotation::Tuple(items) = typecheck_expr(target, ctx)?.normalized() {
                if let Expr::Int(i) = index.as_ref() {
                    let idx = if *i < 0 { items.len() as i64 + *i } else { *i };
                    if idx >= 0 && (idx as usize) < items.len() {
                        return Ok(items[idx as usize].clone());
                    }
                }
                return Ok(items.first().cloned().unwrap_or(TypeAnnotation::Void));
            }
            if let TypeAnnotation::Str = typecheck_expr(target, ctx)?.normalized() {
                return Ok(TypeAnnotation::Char);
            }
            let target_type = typecheck_expr(target, ctx)?;
            let index_type = typecheck_expr(index, ctx)?;

            if !types_compatible(&TypeAnnotation::Int64, &index_type) {
                return Err(LppoError::TypeError {
                    message: "array index must be Int64".to_string(),
                    expected: Some("Int64".to_string()),
                    found: Some(format!("{:?}", index_type)),
                    location: None,
                    suggestion: None,
                });
            }

            match target_type {
                TypeAnnotation::Arr(elem_type) => Ok(*elem_type),
                _ => Err(LppoError::TypeError {
                    message: format!("cannot index into {:?}", target_type),
                    expected: Some("Arr<T>".to_string()),
                    found: Some(format!("{:?}", target_type)),
                    location: None,
                    suggestion: None,
                }),
            }
        }

        Expr::BinaryOp { left, op, right } => {
            let left_type = typecheck_expr(left, ctx)?;
            let right_type = typecheck_expr(right, ctx)?;

            match op {
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::Pow => {
                    // Numeric arithmetic. Integer operands (Int64/Byte) and float
                    // operands (Float32/Float64/Float) may be mixed: the result is
                    // the float operand's type when types differ, otherwise Int64
                    // for two integers or the shared float type for two floats.
                    // Decimal is exact-precision: it wins over Float64/Float32/Int64.
                    let left_is_decimal = matches!(
                        left_type.normalized(),
                        TypeAnnotation::Decimal
                    );
                    let right_is_decimal = matches!(
                        right_type.normalized(),
                        TypeAnnotation::Decimal
                    );
                    let left_is_int = matches!(
                        left_type.normalized(),
                        TypeAnnotation::Int64 | TypeAnnotation::Byte
                    );
                    let right_is_int = matches!(
                        right_type.normalized(),
                        TypeAnnotation::Int64 | TypeAnnotation::Byte
                    );
                    let left_is_float = matches!(
                        left_type.normalized(),
                        TypeAnnotation::Float32 | TypeAnnotation::Float64 | TypeAnnotation::Float
                    );
                    let right_is_float = matches!(
                        right_type.normalized(),
                        TypeAnnotation::Float32 | TypeAnnotation::Float64 | TypeAnnotation::Float
                    );

                    if left_is_decimal || right_is_decimal {
                        return Ok(TypeAnnotation::Decimal);
                    }
                    if left_is_int && right_is_int {
                        return Ok(TypeAnnotation::Int64);
                    }
                    if left_is_float && right_is_float {
                        return Ok(left_type.clone());
                    }
                    if left_is_int && right_is_float {
                        return Ok(right_type.clone());
                    }
                    if left_is_float && right_is_int {
                        return Ok(left_type.clone());
                    }

                    return Err(LppoError::TypeError {
                        message: format!(
                            "arithmetic operator {:?} requires numeric operands",
                            op
                        ),
                        expected: None,
                        found: Some(format!("{:?} and {:?}", left_type, right_type)),
                        location: None,
                        suggestion: Some(
                            "use matching numeric types (Int64/Byte or Float32/Float64/Decimal)".to_string(),
                        ),
                    });
                }

                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => {
                    // Comparisons are allowed between identical types or between any
                    // two numeric types (mixed Int/Float comparisons are supported).
                    let both_numeric =
                        is_numeric_type(&left_type) && is_numeric_type(&right_type);
                    if both_numeric
                        || types_compatible(&left_type, &right_type)
                        || types_compatible(&right_type, &left_type)
                    {
                        return Ok(TypeAnnotation::Bool);
                    }
                    return Err(LppoError::TypeError {
                        message: format!(
                            "comparison requires compatible types, got {:?} and {:?}",
                            left_type, right_type
                        ),
                        expected: Some(format!("{:?}", left_type)),
                        found: Some(format!("{:?}", right_type)),
                        location: None,
                        suggestion: None,
                    });
                }

                BinaryOp::And | BinaryOp::Or => {
                    if !types_compatible(&TypeAnnotation::Bool, &left_type) {
                        return Err(LppoError::TypeError {
                            message: format!("logical operator {:?} requires Bool operands", op),
                            expected: Some("Bool".to_string()),
                            found: Some(format!("{:?}", left_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    if !types_compatible(&TypeAnnotation::Bool, &right_type) {
                        return Err(LppoError::TypeError {
                            message: format!("logical operator {:?} requires Bool operands", op),
                            expected: Some("Bool".to_string()),
                            found: Some(format!("{:?}", right_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    Ok(TypeAnnotation::Bool)
                }

                BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
                    if !types_compatible(&TypeAnnotation::Int64, &left_type) {
                        return Err(LppoError::TypeError {
                            message: format!("bitwise operator {:?} requires Int64 operands", op),
                            expected: Some("Int64".to_string()),
                            found: Some(format!("{:?}", left_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    if !types_compatible(&TypeAnnotation::Int64, &right_type) {
                        return Err(LppoError::TypeError {
                            message: format!("bitwise operator {:?} requires Int64 operands", op),
                            expected: Some("Int64".to_string()),
                            found: Some(format!("{:?}", right_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    Ok(TypeAnnotation::Int64)
                }
            }
        }

        Expr::UnaryOp { op, operand } => {
            let operand_type = typecheck_expr(operand, ctx)?;

            match op {
                UnaryOp::Neg => {
                    if is_numeric_type(&operand_type) {
                        Ok(operand_type.clone())
                    } else {
                        return Err(LppoError::TypeError {
                            message: "negation requires a numeric operand (Int64, Byte, Float32, Float64)".to_string(),
                            expected: Some("Int64, Byte, Float32 or Float64".to_string()),
                            found: Some(format!("{:?}", operand_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                }
                UnaryOp::Not => {
                    if !types_compatible(&TypeAnnotation::Bool, &operand_type) {
                        return Err(LppoError::TypeError {
                            message: "logical not requires Bool operand".to_string(),
                            expected: Some("Bool".to_string()),
                            found: Some(format!("{:?}", operand_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    Ok(TypeAnnotation::Bool)
                }
                UnaryOp::BitNot => {
                    if !types_compatible(&TypeAnnotation::Int64, &operand_type) {
                        return Err(LppoError::TypeError {
                            message: "bitwise not requires Int64 operand".to_string(),
                            expected: Some("Int64".to_string()),
                            found: Some(format!("{:?}", operand_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                    Ok(TypeAnnotation::Int64)
                }
                UnaryOp::Abs => {
                    if is_numeric_type(&operand_type) {
                        Ok(operand_type.clone())
                    } else {
                        return Err(LppoError::TypeError {
                            message: "absolute value requires a numeric operand".to_string(),
                            expected: Some("numeric".to_string()),
                            found: Some(format!("{:?}", operand_type)),
                            location: None,
                            suggestion: None,
                        });
                    }
                }
            }
        }

        Expr::StructInit { name, fields } => {
            let struct_def = ctx
                .structs
                .get(name)
                .ok_or_else(|| LppoError::type_error(format!("unknown struct '{}'", name)))?;
            // No type arguments are carried on Expr::StructInit, so generic
            // structs are instantiated with their type parameters unresolved
            // (TypeParam placeholders). Field types are checked as declared.
            let subs: HashMap<String, TypeAnnotation> = HashMap::new();
            // Collect field types up front so the struct_def borrow is dropped
            // before type-checking field expressions (which need &mut ctx).
            let field_types: std::collections::HashMap<String, TypeAnnotation> = struct_def
                .fields
                .iter()
                .map(|f| (f.name.clone(), substitute_type_params(&f.typ, &subs)))
                .collect();
            for (field_name, expr) in fields.iter() {
                let field_typ = field_types.get(field_name).ok_or_else(|| {
                    LppoError::type_error(format!(
                        "struct '{}' has no field '{}'",
                        name, field_name
                    ))
                })?;
                let expr_type = typecheck_expr(expr, ctx)?;
                if !types_compatible(field_typ, &expr_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "field '{}' of struct '{}' expects {:?} but got {:?}",
                            field_name, name, field_typ, expr_type
                        ),
                        expected: Some(format!("{:?}", field_typ)),
                        found: Some(format!("{:?}", expr_type)),
                        location: None,
                        suggestion: None,
                    });
                }
            }
            Ok(TypeAnnotation::Custom(name.clone()))
        }

        Expr::Call { func, args } => {
            // `vector(e1, e2, ...)` is a variadic builtin: all args must share a
            // numeric element type; result is `Vector<Elem, N>`.
            if let Expr::Var(name) = func.as_ref() {
                if name == "vector" {
                    if args.is_empty() {
                        return Err(LppoError::type_error(
                            "vector requires at least one element".to_string(),
                        ));
                    }
                    let first_type = typecheck_expr(&args[0], ctx)?;
                    if !is_vector_elem_type(&first_type) {
                        return Err(LppoError::type_error(format!(
                            "vector element type must be numeric, got {:?}",
                            first_type
                        )));
                    }
                    for arg in &args[1..] {
                        let arg_type = typecheck_expr(arg, ctx)?;
                        if !types_compatible(&first_type, &arg_type) {
                            return Err(LppoError::TypeError {
                                message: format!(
                                    "vector elements have inconsistent types: {:?} and {:?}",
                                    first_type, arg_type
                                ),
                                expected: Some(format!("{:?}", first_type)),
                                found: Some(format!("{:?}", arg_type)),
                                location: None,
                                suggestion: None,
                            });
                        }
                    }
                    return Ok(TypeAnnotation::Vector {
                        elem: Box::new(first_type),
                        lanes: args.len(),
                    });
                }
            }

            // Vector builtin ops: `vadd`, `vmul`, `vsub`, `vdiv`, `vmin`, `vmax`,
            // `vsqrt`, `vcmp`, `vmask`, `vselect`, `vextract`, `vinsert`.
            if let Expr::Var(name) = func.as_ref() {
                if let Some(ret) = typecheck_vector_op(name, args, ctx)? {
                    return Ok(ret);
                }
            }

            // For now, handle simple variable calls (not complex expressions)
            let proc_name = match func.as_ref() {
                Expr::Var(name) => name.clone(),
                Expr::QualifiedVar(qn) => qualified_name_to_string(qn),
                _ => {
                    // Complex call expressions not yet supported in type checking
                    return Ok(TypeAnnotation::Void);
                }
            };
            // Resolve the callee: either a user procedure or a closure variable
            // of type Fn(...).
            let (param_types, defaults, return_type) =
                if let Some(sig) = ctx.get_procedure(&proc_name) {
                    sig.clone()
                } else if let Some(var_typ) = ctx.get_variable(&proc_name) {
                    match var_typ.normalized() {
                        TypeAnnotation::Fn { params, ret } => (params.clone(), vec![], *ret.clone()),
                        _ => {
                            return Err(LppoError::UnknownProcedure {
                                name: proc_name.clone(),
                                location: None,
                                suggestion: Some(
                                    "check that the procedure is defined and spelled correctly"
                                        .to_string(),
                                ),
                            })
                        }
                    }
                } else {
                    return Err(LppoError::UnknownProcedure {
                        name: proc_name.clone(),
                        location: None,
                        suggestion: Some(
                            "check that the procedure is defined and spelled correctly".to_string(),
                        ),
                    });
                };


            // round accepts either 1 argument (round to integer, backward
            // compatible) or 2 arguments (value, decimal places).
            if proc_name == "round" && (args.len() == 1 || args.len() == 2) {
                // fall through to per-arg type checks below
            } else if proc_name == "sigfigs" {
                // sigfigs accepts Int64/Byte or Float64/Decimal as its single arg
                if args.len() != 1 {
                    return Err(LppoError::TypeError {
                        message: format!("procedure '{}' expects 1 argument but got {}", proc_name, args.len()),
                        expected: Some("1 argument".to_string()),
                        found: Some(format!("{} arguments", args.len())),
                        location: None,
                        suggestion: None,
                    });
                }
                let arg_type = typecheck_expr(&args[0], ctx)?;
                let arg_norm = arg_type.normalized();
                if !matches!(arg_norm, TypeAnnotation::Int64 | TypeAnnotation::Byte | TypeAnnotation::Float64 | TypeAnnotation::Float | TypeAnnotation::Decimal) {
                    return Err(LppoError::TypeError {
                        message: format!("argument to 'sigfigs' must be numeric (Int64/Byte/Float/Decimal), got {:?}", arg_type),
                        expected: Some("Int64/Byte/Float/Decimal".to_string()),
                        found: Some(format!("{:?}", arg_type)),
                        location: None,
                        suggestion: None,
                    });
                }
                return Ok(TypeAnnotation::Int64);
            } else if args.len() != param_types.len() {
                if args.len() > param_types.len() {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "procedure '{}' expects at most {} arguments but got {}",
                            proc_name,
                            param_types.len(),
                            args.len()
                        ),
                        expected: Some(format!("at most {} arguments", param_types.len())),
                        found: Some(format!("{} arguments", args.len())),
                        location: None,
                        suggestion: None,
                    });
                }
                // Every omitted trailing parameter must have a default value.
                for (i, (_ty, default)) in param_types
                    .iter()
                    .zip(defaults.iter())
                    .enumerate()
                    .skip(args.len())
                {
                    if default.is_none() {
                        return Err(LppoError::TypeError {
                            message: format!(
                                "missing argument {} to '{}' and no default value",
                                i + 1,
                                proc_name
                            ),
                            expected: Some(format!("argument {}", i + 1)),
                            found: None,
                            location: None,
                            suggestion: None,
                        });
                    }
                }
            }

            // Type check arguments and collect type parameter substitutions.
            let mut substitutions: HashMap<String, TypeAnnotation> = HashMap::new();
            for (i, (arg, expected_type)) in args.iter().zip(param_types.iter()).enumerate() {
                let arg_type = typecheck_expr(arg, ctx)?;
                if !types_compatible(expected_type, &arg_type) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "argument {} to '{}' has type {:?} but {:?} expected",
                            i + 1,
                            proc_name,
                            arg_type,
                            expected_type
                        ),
                        expected: Some(format!("{:?}", expected_type)),
                        found: Some(format!("{:?}", arg_type)),
                        location: None,
                        suggestion: None,
                    });
                }
                unify_type_param(expected_type, &arg_type, &mut substitutions)?;
            }

            // Apply type parameter substitutions to the return type (type inference).
            let instantiated_return = substitute_type_params(&return_type, &substitutions);
            Ok(instantiated_return)
        }

        Expr::FieldAccess { target, field } => {
            let target_type = typecheck_expr(target, ctx)?;
            match target_type.normalized() {
                TypeAnnotation::Custom(struct_name) | TypeAnnotation::Generic(struct_name, _) => {
                    if let Some(struct_def) = ctx.structs.get(&struct_name) {
                        // Extract concrete type args if the target is a
                        // Generic instantiation (e.g. Box<Int64>).
                        let type_args = match &target_type {
                            TypeAnnotation::Generic(_, args) => args.clone(),
                            _ => Vec::new(),
                        };
                        if let Some(field_typ) =
                            resolve_struct_field_type(struct_def, &type_args, field)
                        {
                            // If the target is a variable or field chain that
                            // was already type-checked, we already have the
                            // target_type. Just return the resolved field type.
                            return Ok(field_typ);
                        }
                        return Err(LppoError::type_error(format!(
                            "struct '{}' has no field '{}'",
                            struct_name, field
                        )));
                    }
                    return Err(LppoError::type_error(format!(
                        "field access not supported on type {:?}",
                        target_type
                    )));
                }
                _ => {
                    return Err(LppoError::type_error(format!(
                        "field access not supported on type {:?}",
                        target_type
                    )));
                }
            }
        }

        Expr::Closure {
            params,
            return_type,
            ..
        } => Ok(TypeAnnotation::Fn {
            params: params.iter().map(|p| p.typ.clone()).collect(),
            ret: Box::new(return_type.clone().unwrap_or(TypeAnnotation::Void)),
        }),

        Expr::Char(_) => Ok(TypeAnnotation::Char),
        Expr::Byte(_) => Ok(TypeAnnotation::Byte),

        Expr::Tuple(items) => {
            let mut types = Vec::with_capacity(items.len());
            for item in items {
                types.push(typecheck_expr(item, ctx)?);
            }
            Ok(TypeAnnotation::Tuple(types))
        }

        Expr::EnumVariant {
            enum_name,
            variant,
            args,
        } => {
            let mut arg_types = Vec::with_capacity(args.len());
            for arg in args {
                arg_types.push(typecheck_expr(arg, ctx)?);
            }
            // Option / Result are built in and always available.
            match enum_name.as_str() {
                "Option" => {
                    if variant == "Some" {
                        let inner = arg_types
                            .first()
                            .cloned()
                            .unwrap_or(TypeAnnotation::Void);
                        Ok(TypeAnnotation::Option(Box::new(inner)))
                    } else {
                        Ok(TypeAnnotation::Option(Box::new(TypeAnnotation::Void)))
                    }
                }
                "Result" => {
                    // `Ok(v)` carries no error type and `Err(e)` no success type;
                    // they are compatible with any Result<T, E>.
                    let ok = arg_types.first().cloned().unwrap_or(TypeAnnotation::Void);
                    let err = arg_types.get(1).cloned().unwrap_or(TypeAnnotation::Void);
                    Ok(TypeAnnotation::Result(Box::new(ok), Box::new(err)))
                }
                _ => {
                    if let Some(def) = ctx.enums.get(enum_name) {
                        // Extract concrete type args if available.
                        let type_args: Vec<TypeAnnotation> = Vec::new();
                        for (i, field_type) in def
                            .variants
                            .iter()
                            .find(|v| v.name == *variant)
                            .map(|v| v.fields.clone())
                            .unwrap_or_default()
                            .iter()
                            .enumerate()
                        {
                            let expected_typ = resolve_enum_variant_field_type(
                                def,
                                &type_args,
                                variant,
                                i,
                            )
                            .unwrap_or_else(|| field_type.clone());
                            if let Some(found) = arg_types.get(i) {
                                if !types_compatible(&expected_typ, found) {
                                    return Err(LppoError::type_error(format!(
                                        "variant '{}::{}' field {} expects {} but got {}",
                                        enum_name,
                                        variant,
                                        i,
                                        expected_typ.display_name(),
                                        found.display_name()
                                    )));
                                }
                            }
                        }
                        return Ok(TypeAnnotation::Custom(enum_name.clone()));
                    }
                    Ok(TypeAnnotation::Custom(format!("{}::{}", enum_name, variant)))
                }
            }
        }

        Expr::Async { .. } => Ok(TypeAnnotation::Custom("Future".to_string())),

        Expr::Spawn { .. } => Ok(TypeAnnotation::Custom("JoinHandle".to_string())),

        Expr::Join(_) => Ok(TypeAnnotation::Void),

        Expr::Await(_) => Ok(TypeAnnotation::Int64),

        Expr::FString { .. } => Ok(TypeAnnotation::Str),

        // For unimplemented expression types, return a placeholder
        _ => Ok(TypeAnnotation::Void),
    }
}

/// Calls whose declared return type cannot express their element type
/// (the runtime is dynamically typed), so `Let` skips the compatibility check.
fn is_polymorphic_collection_call(expr: &Expr) -> bool {
    let name = match expr {
        Expr::Call { func, .. } => match func.as_ref() {
            Expr::Var(n) => n.as_str(),
            _ => return false,
        },
        _ => return false,
    };
    matches!(
        name,
        "vec_new"
            | "vec_push"
            | "vec_set"
            | "map_new"
            | "map_insert"
            | "map_remove"
            | "map_keys"
            | "map_values"
            | "set_new"
            | "set_insert"
            | "set_remove"
            | "set_to_array"
            | "set_items"
            | "tuple_new"
            | "json_parse"
            | "either"
    )
}

/// Check if two types are compatible
fn types_compatible(expected: &TypeAnnotation, actual: &TypeAnnotation) -> bool {
    use TypeAnnotation::*;
    let expected = expected.normalized();
    let actual = actual.normalized();

    let numeric_rank = |t: &TypeAnnotation| -> std::option::Option<u8> {
        match t {
            Int64 => Some(0),
            Byte => Some(1),
            Float32 => Some(2),
            Float64 | Float => Some(3),
            Decimal => Some(4),
            _ => None,
        }
    };

    match (&expected, &actual) {
        (Int64, Int64) => true,
        (Bool, Bool) => true,
        (Char, Char) => true,
        (Decimal, Decimal) => true,
        (Str, Str) => true,
        (Void, Void) => true,
        (Arr(e), Arr(a)) => types_compatible(e, a),
        // The runtime is dynamically typed, so element types of built-in
        // collections are advisory only.
        (Set(_), Set(_)) => true,
        (Custom(e), Custom(a)) => e == a,
        (Generic(e_name, e_params), Generic(a_name, a_params)) => {
            e_name == a_name
                && e_params.len() == a_params.len()
                && e_params
                    .iter()
                    .zip(a_params.iter())
                    .all(|(e, a)| types_compatible(e, a))
        }
        // `None` has no payload, so it fits any Option<T>.
        (Option(_), Option(a)) if matches!(**a, Void) => true,
        (Option(e), Option(a)) => types_compatible(e, a),
        (Result(_, _), Result(a_ok, a_err))
            if matches!(**a_ok, Void) || matches!(**a_err, Void) =>
        {
            true
        }
        (Result(e_ok, e_err), Result(a_ok, a_err)) => {
            types_compatible(e_ok, a_ok) && types_compatible(e_err, a_err)
        }
        (Tuple(e_types), Tuple(a_types)) => {
            e_types.len() == a_types.len()
                && e_types
                    .iter()
                    .zip(a_types.iter())
                    .all(|(e, a)| types_compatible(e, a))
        }
        (Map(..), Map(..)) => true,
        (
            Vector {
                elem: ee,
                lanes: el,
            },
            Vector {
                elem: ae,
                lanes: al,
            },
        ) => el == al && types_compatible(ee, ae),
        (Fn { params: ep, ret: er }, Fn { params: ap, ret: ar }) => {
            ep.len() == ap.len()
                && ep
                    .iter()
                    .zip(ap.iter())
                    .all(|(e, a)| types_compatible(e, a))
                && types_compatible(er, ar)
        }
        (Ref(e_inner, _), Ref(a_inner, _)) => types_compatible(e_inner, a_inner),
        (Own(e_inner), a) | (a, Own(e_inner)) => types_compatible(e_inner, a),
        (Mut(e_inner), a) | (a, Mut(e_inner)) => types_compatible(e_inner, a),
        // Generic type parameters are compatible with anything (placeholders to
        // be unified at call sites). Two params with the same name match each
        // other.
        (TypeParam(e), TypeParam(a)) => e == a,
        (TypeParam(_), _) => true,
        (_, TypeParam(_)) => true,
        // A raw struct/enum type (Custom) is compatible with a generic
        // instantiation (Generic) sharing the same base name. This allows
        // `Box { value: 42 }` (Custom("Box")) to be assigned to
        // `let b: Box<Int64> = ...` (Generic("Box", [Int64])).
        (Generic(name, _), Custom(other)) | (Custom(other), Generic(name, _)) => {
            name == other
        }
        // Numeric widening: expected wider than actual, or same width.
        _ => match (numeric_rank(&expected), numeric_rank(&actual)) {
            (Some(e), Some(a)) => e >= a,
            _ => false,
        },
    }
}

/// Unify `expected` (which may contain `TypeParam` placeholders) with `actual`
/// (a concrete type), recording `TypeParam` -> concrete substitutions.
fn unify_type_param(
    expected: &TypeAnnotation,
    actual: &TypeAnnotation,
    subs: &mut HashMap<String, TypeAnnotation>,
) -> LppoResult<()> {
    use TypeAnnotation::*;
    match (expected, actual) {
        (TypeParam(name), _) => {
            if let Some(prev) = subs.get(name) {
                if !types_compatible(prev, actual) {
                    return Err(LppoError::TypeError {
                        message: format!(
                            "type parameter '{}' cannot be both {:?} and {:?}",
                            name, prev, actual
                        ),
                        expected: Some(format!("{:?}", prev)),
                        found: Some(format!("{:?}", actual)),
                        location: None,
                        suggestion: None,
                    });
                }
            } else {
                subs.insert(name.clone(), actual.clone());
            }
        }
        (Arr(e), Arr(a)) => unify_type_param(e, a, subs)?,
        (Option(e), Option(a)) => unify_type_param(e, a, subs)?,
        (Result(e_ok, e_err), Result(a_ok, a_err)) => {
            unify_type_param(e_ok, a_ok, subs)?;
            unify_type_param(e_err, a_err, subs)?;
        }
        (Map(ek, ev), Map(ak, av)) => {
            unify_type_param(ek, ak, subs)?;
            unify_type_param(ev, av, subs)?;
        }
        (Set(e), Set(a)) => unify_type_param(e, a, subs)?,
        (Tuple(es), Tuple(as_)) => {
            for (e, a) in es.iter().zip(as_.iter()) {
                unify_type_param(e, a, subs)?;
            }
        }
        (Fn { params: ep, ret: er }, Fn { params: ap, ret: ar }) => {
            for (e, a) in ep.iter().zip(ap.iter()) {
                unify_type_param(e, a, subs)?;
            }
            unify_type_param(er, ar, subs)?;
        }
        (Ref(e_inner, _), Ref(a_inner, _)) => unify_type_param(e_inner, a_inner, subs)?,
        (Own(e_inner), a) | (a, Own(e_inner)) => unify_type_param(e_inner, a, subs)?,
        (Mut(e_inner), a) | (a, Mut(e_inner)) => unify_type_param(e_inner, a, subs)?,
        (Generic(en, ep), Generic(an, ap)) => {
            if en != an || ep.len() != ap.len() {
                return Err(LppoError::TypeError {
                    message: format!("generic types {:?} and {:?} do not match", expected, actual),
                    expected: Some(format!("{:?}", expected)),
                    found: Some(format!("{:?}", actual)),
                    location: None,
                    suggestion: None,
                });
            }
            for (e, a) in ep.iter().zip(ap.iter()) {
                unify_type_param(e, a, subs)?;
            }
        }
        (Custom(en), Custom(an)) => {
            if en != an {
                return Err(LppoError::TypeError {
                    message: format!("types {:?} and {:?} do not match", expected, actual),
                    expected: Some(format!("{:?}", expected)),
                    found: Some(format!("{:?}", actual)),
                    location: None,
                    suggestion: None,
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Apply a `TypeParam` -> concrete type substitution to a type annotation.
fn substitute_type_params(
    typ: &TypeAnnotation,
    subs: &HashMap<String, TypeAnnotation>,
) -> TypeAnnotation {
    use TypeAnnotation::*;
    match typ {
        TypeParam(name) => subs.get(name).cloned().unwrap_or_else(|| typ.clone()),
        Arr(inner) => Arr(Box::new(substitute_type_params(inner, subs))),
        Option(inner) => Option(Box::new(substitute_type_params(inner, subs))),
        Result(ok, err) => Result(
            Box::new(substitute_type_params(ok, subs)),
            Box::new(substitute_type_params(err, subs)),
        ),
        Map(k, v) => Map(
            Box::new(substitute_type_params(k, subs)),
            Box::new(substitute_type_params(v, subs)),
        ),
        Set(inner) => Set(Box::new(substitute_type_params(inner, subs))),
        Tuple(items) => Tuple(items.iter().map(|t| substitute_type_params(t, subs)).collect()),
        Fn { params, ret } => Fn {
            params: params.iter().map(|t| substitute_type_params(t, subs)).collect(),
            ret: Box::new(substitute_type_params(ret, subs)),
        },
        Ref(inner, lt) => Ref(Box::new(substitute_type_params(inner, subs)), lt.clone()),
        Own(inner) => Own(Box::new(substitute_type_params(inner, subs))),
        Mut(inner) => Mut(Box::new(substitute_type_params(inner, subs))),
        Generic(name, params) => Generic(
            name.clone(),
            params.iter().map(|t| substitute_type_params(t, subs)).collect(),
        ),
        other => other.clone(),
    }
}

/// Build a `TypeParam` -> concrete type substitution map from a generic
/// definition's parameter names and a list of concrete type arguments.
fn build_type_arg_subs(
    param_names: &[String],
    type_args: &[TypeAnnotation],
) -> Result<HashMap<String, TypeAnnotation>, String> {
    if param_names.len() != type_args.len() {
        return Err(format!(
            "expected {} type arguments but got {}",
            param_names.len(),
            type_args.len()
        ));
    }
    let mut subs = HashMap::new();
    for (name, arg) in param_names.iter().zip(type_args.iter()) {
        subs.insert(name.clone(), arg.clone());
    }
    Ok(subs)
}

/// Resolve a struct field's type given the concrete type arguments used to
/// instantiate the struct. Returns `None` if the field does not exist.
fn resolve_struct_field_type(
    struct_def: &StructDef,
    type_args: &[TypeAnnotation],
    field_name: &str,
) -> Option<TypeAnnotation> {
    let subs = build_type_arg_subs(&struct_def.generic_params, type_args).ok()?;
    struct_def
        .fields
        .iter()
        .find(|f| f.name == field_name)
        .map(|f| substitute_type_params(&f.typ, &subs))
}

/// Resolve an enum variant's field type at `field_idx` given concrete type args.
fn resolve_enum_variant_field_type(
    enum_def: &EnumDef,
    type_args: &[TypeAnnotation],
    variant_name: &str,
    field_idx: usize,
) -> Option<TypeAnnotation> {
    let subs = build_type_arg_subs(&enum_def.generic_params, type_args).ok()?;
    enum_def
        .variants
        .iter()
        .find(|v| v.name == variant_name)
        .and_then(|v| v.fields.get(field_idx))
        .map(|ft| substitute_type_params(ft, &subs))
}

/// True when `t` is a valid numeric vector element type (Int64, Byte, Float32, Float64).
fn is_vector_elem_type(t: &TypeAnnotation) -> bool {
    use TypeAnnotation::*;
    match t.normalized() {
        Int64 | Byte | Float32 | Float64 | Float => true,
        _ => false,
    }
}

/// True when `t` is a numeric scalar type that supports arithmetic and negation.
fn is_numeric_type(t: &TypeAnnotation) -> bool {
    use TypeAnnotation::*;
    matches!(t.normalized(), Int64 | Byte | Float32 | Float64 | Float | Decimal)
}

/// Compute the result type of a compound assignment `left op= right`.
fn compound_op_result_type(
    op: &AssignmentOp,
    left: &TypeAnnotation,
    right: &TypeAnnotation,
) -> LppoResult<TypeAnnotation> {
    use TypeAnnotation::*;

    let left_num = is_numeric_type(left);
    let right_num = is_numeric_type(right);

    match op {
        AssignmentOp::AddEq
        | AssignmentOp::SubEq
        | AssignmentOp::MulEq
        | AssignmentOp::DivEq
        | AssignmentOp::ModEq
        | AssignmentOp::PowEq => {
            if !left_num || !right_num {
                return Err(LppoError::type_error(format!(
                    "compound assignment {:?} requires numeric operands, got {:?} and {:?}",
                    op, left, right
                )));
            }
            // Widening: any float operand promotes to float; Float64 wins.
            let left_is_f64 = matches!(left.normalized(), Float64 | Float);
            let right_is_f64 = matches!(right.normalized(), Float64 | Float);
            let left_is_f32 = matches!(left.normalized(), Float32);
            let right_is_f32 = matches!(right.normalized(), Float32);
            if matches!(left.normalized(), Decimal) || matches!(right.normalized(), Decimal) {
                Ok(Decimal)
            } else if left_is_f64 || right_is_f64 {
                Ok(Float64)
            } else if left_is_f32 || right_is_f32 {
                Ok(Float32)
            } else {
                Ok(Int64)
            }
        }
        AssignmentOp::BitAndEq
        | AssignmentOp::BitOrEq
        | AssignmentOp::BitXorEq
        | AssignmentOp::LShiftEq
        | AssignmentOp::RShiftEq => {
            if !matches!(left.normalized(), Int64 | Byte)
                || !matches!(right.normalized(), Int64 | Byte)
            {
                return Err(LppoError::type_error(format!(
                    "compound assignment {:?} requires Int64/Byte operands, got {:?} and {:?}",
                    op, left, right
                )));
            }
            Ok(Int64)
        }
        AssignmentOp::Assign => Ok(left.clone()),
    }
}

/// True when `t` is a `Vector<_, _>` type.
fn is_vector_type(t: &TypeAnnotation) -> bool {
    matches!(t.normalized(), TypeAnnotation::Vector { .. })
}

/// Extract the element type and lane count of a `Vector` type, if applicable.
fn vector_elem_and_lanes(t: &TypeAnnotation) -> Option<(TypeAnnotation, usize)> {
    match t.normalized() {
        TypeAnnotation::Vector { elem, lanes } => Some((*elem, lanes)),
        _ => None,
    }
}

/// Type-check a vector builtin call. Returns `Some(return_type)` when `name` is a
/// vector builtin, otherwise `None`.
fn typecheck_vector_op(
    name: &str,
    args: &[Expr],
    ctx: &mut TypeContext,
) -> LppoResult<Option<TypeAnnotation>> {
    use TypeAnnotation::*;

    fn vec_arg(
        i: usize,
        args: &[Expr],
        ctx: &mut TypeContext,
        name: &str,
    ) -> LppoResult<(TypeAnnotation, usize)> {
        let arg_type = typecheck_expr(&args[i], ctx)?;
        vector_elem_and_lanes(&arg_type)
            .ok_or_else(|| {
                LppoError::type_error(format!("argument {} to '{}' must be a vector", i + 1, name))
            })
    }

    let lanes_match = |a: usize, b: usize| -> LppoResult<()> {
        if a != b {
            return Err(LppoError::type_error(format!(
                "vector operands to '{}' must have the same lane count",
                name
            )));
        }
        Ok(())
    };

    match name {
        "vadd" | "vmul" | "vsub" | "vdiv" | "vmin" | "vmax"
        | "vaddf" | "vmulf" | "vsubf" | "vdivf" | "vminf" | "vmaxf" => {
            if args.len() != 2 {
                return Err(LppoError::type_error(format!(
                    "'{}' requires 2 vector arguments",
                    name
                )));
            }
            let (elem1, lanes1) = vec_arg(0, args, ctx, name)?;
            let (elem2, _lanes2) = vec_arg(1, args, ctx, name)?;
            lanes_match(lanes1, _lanes2)?;
            let float_only = name.ends_with('f');
            if float_only {
                if !matches!(
                    elem1.normalized(),
                    TypeAnnotation::Float32 | TypeAnnotation::Float64 | TypeAnnotation::Float
                ) || !matches!(
                    elem2.normalized(),
                    TypeAnnotation::Float32 | TypeAnnotation::Float64 | TypeAnnotation::Float
                ) {
                    return Err(LppoError::type_error(format!(
                        "'{}' requires float vector elements",
                        name
                    )));
                }
            } else if !is_vector_elem_type(&elem1) || !is_vector_elem_type(&elem2) {
                return Err(LppoError::type_error(format!(
                    "'{}' requires numeric vector elements",
                    name
                )));
            }
            Ok(Some(Vector {
                elem: Box::new(elem1),
                lanes: lanes1,
            }))
        }
        "vsqrt" | "vsqrtf" => {
            if args.len() != 1 {
                return Err(LppoError::type_error("vsqrt requires 1 vector argument".to_string()));
            }
            let (elem, lanes) = vec_arg(0, args, ctx, name)?;
            if name.ends_with('f') {
                if !matches!(
                    elem.normalized(),
                    TypeAnnotation::Float32 | TypeAnnotation::Float64 | TypeAnnotation::Float
                ) {
                    return Err(LppoError::type_error(
                        "vsqrtf requires float vector elements".to_string(),
                    ));
                }
            } else if !is_vector_elem_type(&elem) {
                return Err(LppoError::type_error(
                    "vsqrt requires numeric vector elements".to_string(),
                ));
            }
            Ok(Some(Vector {
                elem: Box::new(elem),
                lanes,
            }))
        }
        "vcmp" | "vcmpf" => {
            if args.len() != 3 {
                return Err(LppoError::type_error(
                    "vcmp requires 3 arguments (vec_a, vec_b, op)".to_string(),
                ));
            }
            let (_, lanes1) = vec_arg(0, args, ctx, name)?;
            let (_, lanes2) = vec_arg(1, args, ctx, name)?;
            lanes_match(lanes1, lanes2)?;
            let op_type = typecheck_expr(&args[2], ctx)?;
            if !matches!(op_type.normalized(), Str) {
                return Err(LppoError::type_error(
                    "vcmp op argument must be a string".to_string(),
                ));
            }
            Ok(Some(Vector {
                elem: Box::new(Bool),
                lanes: lanes1,
            }))
        }
        "vmask" => {
            if args.len() != 1 {
                return Err(LppoError::type_error("vmask requires 1 vector argument".to_string()));
            }
            let (_elem, lanes) = vec_arg(0, args, ctx, name)?;
            Ok(Some(Int64))
        }
        "vselect" => {
            if args.len() != 3 {
                return Err(LppoError::type_error(
                    "vselect requires 3 arguments (mask, a, b)".to_string(),
                ));
            }
            let mask_type = typecheck_expr(&args[0], ctx)?;
            if !matches!(mask_type.normalized(), Int64) {
                return Err(LppoError::type_error(
                    "vselect mask argument must be Int64".to_string(),
                ));
            }
            let (elem1, lanes1) = vec_arg(1, args, ctx, name)?;
            let (_elem2, lanes2) = vec_arg(2, args, ctx, name)?;
            lanes_match(lanes1, lanes2)?;
            Ok(Some(Vector {
                elem: Box::new(elem1),
                lanes: lanes1,
            }))
        }
        "vextract" => {
            if args.len() != 2 {
                return Err(LppoError::type_error(
                    "vextract requires 2 arguments (vector, index)".to_string(),
                ));
            }
            let (elem, _lanes) = vec_arg(0, args, ctx, name)?;
            let idx_type = typecheck_expr(&args[1], ctx)?;
            if !matches!(idx_type.normalized(), Int64) {
                return Err(LppoError::type_error(
                    "vextract index must be Int64".to_string(),
                ));
            }
            Ok(Some(elem))
        }
        "vinsert" => {
            if args.len() != 3 {
                return Err(LppoError::type_error(
                    "vinsert requires 3 arguments (vector, index, value)".to_string(),
                ));
            }
            let (elem, lanes) = vec_arg(0, args, ctx, name)?;
            let idx_type = typecheck_expr(&args[1], ctx)?;
            if !matches!(idx_type.normalized(), Int64) {
                return Err(LppoError::type_error(
                    "vinsert index must be Int64".to_string(),
                ));
            }
            let val_type = typecheck_expr(&args[2], ctx)?;
            if !types_compatible(&elem, &val_type) {
                return Err(LppoError::type_error(
                    "vinsert value type must match vector element type".to_string(),
                ));
            }
            Ok(Some(Vector {
                elem: Box::new(elem),
                lanes,
            }))
        }
        _ => Ok(None),
    }
}

/// Convert qualified name to string
fn qualified_name_to_string(qn: &QualifiedName) -> String {
    if qn.path.is_empty() {
        qn.name.clone()
    } else {
        format!("{}::{}", qn.path.join("::"), qn.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_type_compatible() {
        assert!(types_compatible(
            &TypeAnnotation::Int64,
            &TypeAnnotation::Int64
        ));
        assert!(types_compatible(
            &TypeAnnotation::Bool,
            &TypeAnnotation::Bool
        ));
        assert!(!types_compatible(
            &TypeAnnotation::Int64,
            &TypeAnnotation::Bool
        ));

        let arr_int = TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64));
        let arr_int2 = TypeAnnotation::Arr(Box::new(TypeAnnotation::Int64));
        assert!(types_compatible(&arr_int, &arr_int2));
    }

    #[test]
    fn test_expr_type_checking() {
        let mut ctx = TypeContext::new();
        ctx.add_variable("x".to_string(), TypeAnnotation::Int64);

        // Test integer literal
        assert_eq!(
            typecheck_expr(&Expr::Int(42), &mut ctx).unwrap(),
            TypeAnnotation::Int64
        );

        // Test boolean literal
        assert_eq!(
            typecheck_expr(&Expr::Bool(true), &mut ctx).unwrap(),
            TypeAnnotation::Bool
        );

        // Test variable lookup
        assert_eq!(
            typecheck_expr(&Expr::Var("x".to_string()), &mut ctx).unwrap(),
            TypeAnnotation::Int64
        );

        // Test unknown variable
        assert!(typecheck_expr(&Expr::Var("y".to_string()), &mut ctx).is_err());
    }

    #[test]
    fn test_binary_op_type_checking() {
        let mut ctx = TypeContext::new();

        // Test arithmetic: 1 + 2
        let expr = Expr::BinaryOp {
            left: Box::new(Expr::Int(1)),
            op: BinaryOp::Add,
            right: Box::new(Expr::Int(2)),
        };
        assert_eq!(typecheck_expr(&expr, &mut ctx).unwrap(), TypeAnnotation::Int64);

        // Test comparison: 1 < 2
        let expr = Expr::BinaryOp {
            left: Box::new(Expr::Int(1)),
            op: BinaryOp::Lt,
            right: Box::new(Expr::Int(2)),
        };
        assert_eq!(typecheck_expr(&expr, &mut ctx).unwrap(), TypeAnnotation::Bool);

        // Test logical: true and false
        let expr = Expr::BinaryOp {
            left: Box::new(Expr::Bool(true)),
            op: BinaryOp::And,
            right: Box::new(Expr::Bool(false)),
        };
        assert_eq!(typecheck_expr(&expr, &mut ctx).unwrap(), TypeAnnotation::Bool);
    }

    #[test]
    fn test_array_type_checking() {
        let mut ctx = TypeContext::new();

        // Test homogeneous array
        let expr = Expr::Array(vec![Expr::Int(1), Expr::Int(2), Expr::Int(3)]);
        let result = typecheck_expr(&expr, &mut ctx).unwrap();
        assert!(matches!(result, TypeAnnotation::Arr(_)));

        // Test heterogeneous array (should fail)
        let expr = Expr::Array(vec![Expr::Int(1), Expr::Bool(true)]);
        assert!(typecheck_expr(&expr, &mut ctx).is_err());
    }

    #[test]
    fn test_move_after_move() {
        use crate::ast::OwnershipKind;
        let mut ctx = TypeContext::new();
        ctx.add_variable_with_ownership("x".to_string(), TypeAnnotation::Int64, OwnershipKind::Own);

        // First move should succeed
        assert!(ctx.mark_moved("x").is_ok());

        // Second move should fail
        assert!(ctx.mark_moved("x").is_err());

        // Access after move should fail
        assert!(ctx.check_variable_access("x").is_err());
    }

    #[test]
    fn test_ownership_tracking() {
        use crate::ast::OwnershipKind;
        let mut ctx = TypeContext::new();

        // Add owned variable
        ctx.add_variable_with_ownership("x".to_string(), TypeAnnotation::Int64, OwnershipKind::Own);

        // Should be accessible
        assert!(ctx.check_variable_access("x").is_ok());
        assert!(!ctx.is_moved("x"));

        // After moving, should not be accessible
        ctx.mark_moved("x").unwrap();
        assert!(ctx.is_moved("x"));
        assert!(ctx.check_variable_access("x").is_err());
    }
}
