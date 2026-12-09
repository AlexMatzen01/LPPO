use crate::ast::{
    AssignmentOp, BinaryOp, CatchClause, EnumDef, EnumVariant, Expr, FStringPart, ImplBlock,
    LoopHint, MemoryLocation, Module, OwnershipKind, Parameter, Procedure, Program, QualifiedName,
    Statement, StructDef, StructField, TraitDef, TraitMethod, TypeAlias, TypeAnnotation,
    UnaryOp, UseDeclaration, UseItems,
};
use crate::error::{LppoError, LppoResult};
use crate::lexer::{Lexer, Token};

/// Parses LPPO source code into an abstract syntax tree.
pub fn parse_program(source: &str) -> LppoResult<Program> {
    let mut parser = Parser::new(source)?;
    parser.parse_program()
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    lookahead: Token,
    position: crate::error::SourceLocation,
    pending: Option<Token>,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> LppoResult<Self> {
        let mut lexer = Lexer::new(source);
        let lookahead = lexer.next_token()?;
        let position = lexer.position();
        Ok(Self {
            lexer,
            lookahead,
            position,
            pending: None,
        })
    }

    fn parse_struct(&mut self, is_public: bool, keyword: Token) -> LppoResult<StructDef> {
        self.expect(keyword)?;
        let name = self.parse_name("struct name")?;
        let generic_params = self.parse_generic_params()?;
        self.skip_where_clause()?;
        self.expect(Token::LBrace)?;
        let mut fields = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            if self.lookahead == Token::RBrace {
                break;
            }
            let field_public = if self.lookahead == Token::Pub {
                self.advance()?;
                true
            } else {
                false
            };
            let field_name = self.parse_name("field name")?;
            self.expect(Token::Colon)?;
            let typ = self.parse_type()?;
            if self.lookahead == Token::Comma || self.lookahead == Token::Semicolon {
                self.advance()?;
            }
            fields.push(StructField {
                name: field_name,
                typ,
                is_public: field_public,
            });
        }
        self.expect(Token::RBrace)?;
        Ok(StructDef {
            name,
            fields,
            methods: Vec::new(),
            is_public,
            generic_params,
        })
    }

    fn parse_enum(&mut self, is_public: bool) -> LppoResult<EnumDef> {
        self.expect(Token::Enum)?;
        let name = self.parse_name("enum name")?;
        let generic_params = self.parse_generic_params()?;
        self.skip_where_clause()?;
        self.expect(Token::LBrace)?;
        let mut variants = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            if self.lookahead == Token::RBrace {
                break;
            }
            let variant_name = self.parse_name("enum variant")?;
            let mut fields = Vec::new();
            if self.lookahead == Token::LParen {
                self.advance()?;
                if self.lookahead != Token::RParen {
                    loop {
                        fields.push(self.parse_type()?);
                        if self.lookahead == Token::Comma {
                            self.advance()?;
                            continue;
                        }
                        break;
                    }
                }
                self.expect(Token::RParen)?;
            }
            if self.lookahead == Token::Comma {
                self.advance()?;
            }
            variants.push(EnumVariant {
                name: variant_name,
                fields,
            });
        }
        self.expect(Token::RBrace)?;
        Ok(EnumDef {
            name,
            variants,
            is_public,
            generic_params,
        })
    }

    fn parse_trait(&mut self, is_public: bool) -> LppoResult<TraitDef> {
        self.expect(Token::Trait)?;
        let name = self.parse_name("trait name")?;
        self.expect(Token::LBrace)?;
        let mut methods = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            if self.lookahead == Token::RBrace {
                break;
            }
            if self.lookahead == Token::Pub {
                self.advance()?; // visibility inside trait method is redundant, ignore
            }
            self.expect(Token::Proc)?;
            let method_name = self.parse_name("trait method name")?;
            let params = self.parse_parameter_list()?;
            let return_type = if self.lookahead == Token::Arrow {
                self.advance()?;
                self.parse_type()?
            } else {
                TypeAnnotation::Void
            };
            self.expect(Token::Semicolon)?;
            methods.push(TraitMethod {
                name: method_name,
                params,
                return_type,
            });
        }
        self.expect(Token::RBrace)?;
        Ok(TraitDef {
            name,
            methods,
            is_public,
        })
    }

    fn parse_effect(&mut self, is_public: bool) -> LppoResult<TraitDef> {
        self.expect(Token::Effect)?;
        let name = self.parse_name("effect name")?;
        self.expect(Token::LBrace)?;
        let mut methods = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            if self.lookahead == Token::RBrace {
                break;
            }
            if self.lookahead == Token::Pub {
                self.advance()?;
            }
            self.expect(Token::Proc)?;
            let method_name = self.parse_name("effect procedure name")?;
            let params = self.parse_parameter_list()?;
            let return_type = if self.lookahead == Token::Arrow {
                self.advance()?;
                self.parse_type()?
            } else {
                TypeAnnotation::Void
            };
            if self.lookahead == Token::Semicolon {
                self.advance()?;
            }
            methods.push(TraitMethod {
                name: method_name,
                params,
                return_type,
            });
        }
        self.expect(Token::RBrace)?;
        Ok(TraitDef {
            name,
            methods,
            is_public,
        })
    }

    fn parse_impl(&mut self, _is_public: bool) -> LppoResult<ImplBlock> {
        self.expect(Token::Impl)?;
        let target_or_trait = self.parse_name("impl target")?;
        let (trait_name, type_name) = if self.lookahead == Token::For {
            self.advance()?;
            let typ = self.parse_type()?;
            let type_name = self.type_to_string(&typ);
            (Some(target_or_trait), type_name)
        } else {
            (None, target_or_trait)
        };
        self.expect(Token::LBrace)?;
        let mut methods = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            if self.lookahead == Token::RBrace {
                break;
            }
            methods.push(self.parse_procedure(false)?);
        }
        self.expect(Token::RBrace)?;
        Ok(ImplBlock {
            trait_name,
            type_name,
            methods,
        })
    }

    fn parse_program(&mut self) -> LppoResult<Program> {
        let mut use_declarations = Vec::new();
        let mut type_aliases = Vec::new();
        let mut modules = Vec::new();
        let mut procedures = Vec::new();
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        let mut traits = Vec::new();
        let mut impls = Vec::new();
        let mut const_decls = Vec::new();
        let mut ring0 = false;
        let mut seen_declaration = false;

        while self.lookahead != Token::Eof {
            self.skip_attributes()?;
            match &self.lookahead {
                Token::Ring => {
                    if seen_declaration {
                        return Err(LppoError::unexpected_token_at(
                            "ring 0 must be declared before any other declaration",
                            "ring",
                            self.position.clone(),
                        ));
                    }
                    self.advance()?; // consume 'ring'
                    match &self.lookahead {
                        Token::Number(n) if *n == 0 => {
                            self.advance()?;
                        }
                        _ => {
                            return Err(LppoError::unexpected_token_at(
                                "expected '0' after 'ring'",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        }
                    }
                    self.expect(Token::Semicolon)?;
                    ring0 = true;
                    seen_declaration = true;
                    continue;
                }
                Token::Use => {
                    use_declarations.push(self.parse_use_declaration()?);
                }
                Token::TypeDef => {
                    type_aliases.push(self.parse_type_alias()?);
                }
                Token::Module => {
                    modules.push(self.parse_module()?);
                }
                Token::Struct => {
                    structs.push(self.parse_struct(false, Token::Struct)?);
                }
                Token::Class => {
                    structs.push(self.parse_struct(false, Token::Class)?);
                }
                Token::Enum => {
                    enums.push(self.parse_enum(false)?);
                }
                Token::Trait => {
                    traits.push(self.parse_trait(false)?);
                }
                Token::Effect => {
                    traits.push(self.parse_effect(false)?);
                }
                Token::Impl => {
                    impls.push(self.parse_impl(false)?);
                }
                Token::Pub => {
                    self.advance()?;
                    self.skip_attributes()?;
                    match self.lookahead {
                        Token::Struct => structs.push(self.parse_struct(true, Token::Struct)?),
                        Token::Class => structs.push(self.parse_struct(true, Token::Class)?),
                        Token::Enum => enums.push(self.parse_enum(true)?),
                        Token::Trait => traits.push(self.parse_trait(true)?),
                        Token::Effect => traits.push(self.parse_effect(true)?),
                        Token::Impl => impls.push(self.parse_impl(true)?),
                        Token::Proc | Token::Unsafe | Token::Async => {
                            procedures.push(self.parse_procedure(true)?)
                        }
                        _ => {
                            return Err(LppoError::unexpected_token_at(
                                "declaration after pub",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        }
                    }
                }
                Token::Proc | Token::Unsafe | Token::Async => {
                    procedures.push(self.parse_procedure(false)?);
                }
                Token::Const => {
                    const_decls.push(self.parse_const()?);
                }
                _ => {
                    return Err(LppoError::unexpected_token_at(
                        "use, type, module, procedure, or const declaration",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                }
            }
            seen_declaration = true;
        }
        Ok(Program {
            ring0,
            use_declarations,
            type_aliases,
            modules,
            procedures,
            structs,
            enums,
            traits,
            impls,
            const_decls,
        })
    }

    fn parse_module(&mut self) -> LppoResult<Module> {
        self.expect(Token::Module)?;
        let name = match self.lookahead.clone() {
            Token::Identifier(name) => {
                self.advance()?;
                name
            }
            _ => {
                return Err(LppoError::unexpected_token_at(
                    "module name",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ))
            }
        };

        self.expect(Token::LBrace)?;
        let mut procedures = Vec::new();
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        while self.lookahead != Token::RBrace {
            self.skip_attributes()?;
            match self.lookahead {
                Token::Struct => structs.push(self.parse_struct(false, Token::Struct)?),
                Token::Class => structs.push(self.parse_struct(false, Token::Class)?),
                Token::Enum => enums.push(self.parse_enum(false)?),
                Token::Pub => {
                    self.advance()?;
                    self.skip_attributes()?;
                    match self.lookahead {
                        Token::Struct => structs.push(self.parse_struct(true, Token::Struct)?),
                        Token::Class => structs.push(self.parse_struct(true, Token::Class)?),
                        Token::Enum => enums.push(self.parse_enum(true)?),
                        Token::Proc | Token::Unsafe | Token::Async => {
                            procedures.push(self.parse_procedure(true)?)
                        }
                        _ => {
                            return Err(LppoError::unexpected_token_at(
                                "module declaration after pub",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        }
                    }
                }
                Token::Proc | Token::Unsafe | Token::Async => {
                    procedures.push(self.parse_procedure(false)?)
                }
                _ => {
                    return Err(LppoError::unexpected_token_at(
                        "module declaration",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                }
            }
        }
        self.expect(Token::RBrace)?;

        Ok(Module {
            name,
            procedures,
            structs,
            enums,
        })
    }

    fn parse_use_declaration(&mut self) -> LppoResult<UseDeclaration> {
        self.expect(Token::Use)?;

        // Parse the path and items: std::collections::{Vec, HashMap}
        let mut path = Vec::new();
        loop {
            if let Some(name) = self.token_as_identifier(&self.lookahead.clone()) {
                path.push(name);
                self.advance()?;
            } else {
                return Err(LppoError::unexpected_token_at(
                    "module path",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ));
            }

            if self.lookahead == Token::DoubleColon {
                self.advance()?;
                // Check if next is * or { - if so, we're at the import list
                if self.lookahead == Token::Star || self.lookahead == Token::LBrace {
                    break;
                }
                // Otherwise continue parsing the path
            } else {
                break;
            }
        }

        // Now parse the items to import
        let items = if self.lookahead == Token::Star {
            self.advance()?;
            UseItems::All
        } else if self.lookahead == Token::LBrace {
            self.advance()?;
            let mut items = Vec::new();
            loop {
                if let Some(name) = self.token_as_identifier(&self.lookahead.clone()) {
                    items.push(name);
                    self.advance()?;
                } else {
                    return Err(LppoError::unexpected_token_at(
                        "item name",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                }

                if self.lookahead == Token::Comma {
                    self.advance()?;
                } else {
                    break;
                }
            }
            self.expect(Token::RBrace)?;
            UseItems::Items(items)
        } else {
            // Single item - import the last element in path
            let last = path.pop().ok_or_else(|| {
                LppoError::unexpected_token_at("module name", "empty path", self.position.clone())
            })?;
            UseItems::Single(last)
        };

        self.expect(Token::Semicolon)?;

        Ok(UseDeclaration { path, items })
    }

    fn parse_type_alias(&mut self) -> LppoResult<TypeAlias> {
        // Check for pub modifier
        let is_public = if self.lookahead == Token::Pub {
            self.advance()?;
            true
        } else {
            false
        };

        self.expect(Token::TypeDef)?;

        let name = match self.lookahead.clone() {
            Token::Identifier(name) => {
                self.advance()?;
                name
            }
            _ => {
                return Err(LppoError::unexpected_token_at(
                    "type alias name",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ));
            }
        };

        // Parse generic parameters if present: <T, U>
        let mut generic_params = Vec::new();
        if self.lookahead == Token::Less {
            self.advance()?;
            loop {
                match self.lookahead.clone() {
                    Token::Identifier(param) => {
                        generic_params.push(param);
                        self.advance()?;
                    }
                    _ => {
                        return Err(LppoError::unexpected_token_at(
                            "generic parameter",
                            &format!("{:?}", self.lookahead),
                            self.position.clone(),
                        ));
                    }
                }

                if self.lookahead == Token::Comma {
                    self.advance()?;
                } else {
                    break;
                }
            }
            self.expect(Token::Greater)?;
        }

        self.expect(Token::Equals)?;

        let typ = self.parse_type()?;

        self.expect(Token::Semicolon)?;

        Ok(TypeAlias {
            name,
            typ,
            is_public,
            generic_params,
        })
    }

    fn parse_procedure(&mut self, pre_pub: bool) -> LppoResult<Procedure> {
        // Check for pub and unsafe modifiers
        let mut is_public = pre_pub;
        if !is_public && self.lookahead == Token::Pub {
            self.advance()?;
            is_public = true;
        }

        let is_unsafe = if self.lookahead == Token::Unsafe {
            self.advance()?;
            true
        } else {
            false
        };

        // Optional async modifier (currently ignored at runtime)
        if self.lookahead == Token::Async {
            self.advance()?;
        }

        self.expect(Token::Proc)?;
        let name = self.parse_name("procedure name")?;

        // Parse optional lifetime parameters <'a, 'b> and/or generic type
        // parameters <T, U>. Both share the `<...>` syntax; lifetimes are
        // `Token::Lifetime`, type params are plain identifiers.
        let mut lifetimes = Vec::new();
        let mut generic_params = Vec::new();
        if self.lookahead == Token::Less {
            self.advance()?;
            loop {
                match self.lookahead.clone() {
                    Token::Lifetime(lt) => {
                        lifetimes.push(lt);
                        self.advance()?;
                    }
                    Token::Identifier(_) => {
                        generic_params.push(self.parse_name("generic parameter")?);
                    }
                    _ => {
                        return Err(LppoError::unexpected_token_at(
                            "lifetime or generic parameter",
                            &format!("{:?}", self.lookahead),
                            self.position.clone(),
                        ));
                    }
                }
                if self.lookahead == Token::Comma {
                    self.advance()?;
                    continue;
                }
                break;
            }
            self.expect(Token::Greater)?;
        }

        let params = self.parse_parameter_list()?;

        // Optional return type annotation (for old syntax compatibility)
        let return_type = if self.lookahead == Token::Arrow {
            self.advance()?;
            self.parse_type()?
        } else {
            // Default to Void for old syntax
            TypeAnnotation::Void
        };

        self.expect(Token::LBrace)?;
        let mut statements = Vec::new();
        while self.lookahead != Token::RBrace {
            statements.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Procedure {
            name,
            params,
            return_type,
            lifetimes,
            generic_params,
            statements,
            is_public,
            is_unsafe,
        })
    }

    fn parse_type(&mut self) -> LppoResult<TypeAnnotation> {
        match &self.lookahead {
            Token::TypeInt64 => {
                self.advance()?;
                Ok(TypeAnnotation::Int64)
            }
            Token::TypeBool => {
                self.advance()?;
                Ok(TypeAnnotation::Bool)
            }
            Token::TypeStr => {
                self.advance()?;
                Ok(TypeAnnotation::Str)
            }
            Token::TypeVoid => {
                self.advance()?;
                Ok(TypeAnnotation::Void)
            }
            Token::TypeArr => {
                self.advance()?;
                self.expect(Token::Less)?;
                let inner = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Arr(Box::new(inner)))
            }
            Token::TypeOption => {
                self.advance()?;
                self.expect(Token::Less)?;
                let inner = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Option(Box::new(inner)))
            }
            Token::TypeResult => {
                self.advance()?;
                self.expect(Token::Less)?;
                let ok = self.parse_type()?;
                self.expect(Token::Comma)?;
                let err = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Result(Box::new(ok), Box::new(err)))
            }
            Token::TypeF32 => {
                self.advance()?;
                Ok(TypeAnnotation::Float32)
            }
            Token::TypeF64 => {
                self.advance()?;
                Ok(TypeAnnotation::Float64)
            }
            Token::TypeDecimal => {
                self.advance()?;
                Ok(TypeAnnotation::Decimal)
            }
            Token::TypeChar => {
                self.advance()?;
                Ok(TypeAnnotation::Char)
            }
            Token::TypeByte => {
                self.advance()?;
                Ok(TypeAnnotation::Byte)
            }
            Token::TypeVec | Token::TypeArray => {
                self.advance()?;
                self.expect(Token::Less)?;
                let inner = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Arr(Box::new(inner)))
            }
            Token::TypeVector => {
                self.advance()?;
                self.expect(Token::Less)?;
                let elem = self.parse_type()?;
                self.expect(Token::Comma)?;
                let lanes_tok = self.expect_lanes()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Vector {
                    elem: Box::new(elem),
                    lanes: lanes_tok,
                })
            }
            Token::TypeHashSet => {
                self.advance()?;
                self.expect(Token::Less)?;
                let inner = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Set(Box::new(inner)))
            }
            Token::TypeTuple => {
                self.advance()?;
                self.expect(Token::Less)?;
                let mut items = Vec::new();
                loop {
                    items.push(self.parse_type()?);
                    if self.lookahead == Token::Comma {
                        self.advance()?;
                    } else {
                        break;
                    }
                }
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Tuple(items))
            }
            Token::TypeFn => {
                self.advance()?;
                self.expect(Token::LParen)?;
                let mut params = Vec::new();
                if self.lookahead != Token::RParen {
                    loop {
                        params.push(self.parse_type()?);
                        if self.lookahead == Token::Comma {
                            self.advance()?;
                        } else {
                            break;
                        }
                    }
                }
                self.expect(Token::RParen)?;
                let ret = if self.lookahead == Token::Arrow {
                    self.advance()?;
                    self.parse_type()?
                } else {
                    TypeAnnotation::Void
                };
                Ok(TypeAnnotation::Fn {
                    params,
                    ret: Box::new(ret),
                })
            }
            Token::LParen => {
                self.advance()?;
                let mut items = vec![self.parse_type()?];
                let mut is_tuple = false;
                while self.lookahead == Token::Comma {
                    is_tuple = true;
                    self.advance()?;
                    if self.lookahead == Token::RParen {
                        break;
                    }
                    items.push(self.parse_type()?);
                }
                self.expect(Token::RParen)?;
                if is_tuple {
                    Ok(TypeAnnotation::Tuple(items))
                } else {
                    Ok(items.remove(0))
                }
            }
            Token::Ref => {
                self.advance()?;
                let lifetime = if let Token::Lifetime(lt) = &self.lookahead {
                    let lt = lt.clone();
                    self.advance()?;
                    Some(lt)
                } else {
                    None
                };
                let inner = if self.lookahead == Token::Less {
                    self.advance()?;
                    let inner = self.parse_type()?;
                    self.expect(Token::Greater)?;
                    inner
                } else {
                    self.parse_type()?
                };
                Ok(TypeAnnotation::Ref(Box::new(inner), lifetime))
            }
            Token::Mut => {
                self.advance()?;
                let inner = if self.lookahead == Token::Less {
                    self.advance()?;
                    let inner = self.parse_type()?;
                    self.expect(Token::Greater)?;
                    inner
                } else {
                    self.parse_type()?
                };
                Ok(TypeAnnotation::Mut(Box::new(inner)))
            }
            Token::Own => {
                self.advance()?;
                let inner = if self.lookahead == Token::Less {
                    self.advance()?;
                    let inner = self.parse_type()?;
                    self.expect(Token::Greater)?;
                    inner
                } else {
                    self.parse_type()?
                };
                Ok(TypeAnnotation::Own(Box::new(inner)))
            }
            Token::TypeHashMap => {
                self.advance()?;
                self.expect(Token::Less)?;
                let key = self.parse_type()?;
                self.expect(Token::Comma)?;
                let val = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(TypeAnnotation::Map(Box::new(key), Box::new(val)))
            }
            // Handle generic type tokens like Vec, HashMap, etc.
            tok if self.token_as_identifier(tok).is_some() => {
                let type_name = self.token_as_identifier(tok).unwrap();
                self.advance()?;

                // Check for generic parameters: <T, U, ...>
                if self.lookahead == Token::Less {
                    self.advance()?;
                    let mut type_params = Vec::new();

                    loop {
                        type_params.push(self.parse_type()?);

                        if self.lookahead == Token::Comma {
                            self.advance()?;
                        } else {
                            break;
                        }
                    }

                    self.expect(Token::Greater)?;
                    Ok(TypeAnnotation::Generic(type_name, type_params))
                } else {
                    // Simple custom type (might be a type alias)
                    Ok(TypeAnnotation::Custom(type_name))
                }
            }
            _ => Err(LppoError::unexpected_token_at(
                "type annotation",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            )),
        }
    }

    fn parse_match_arm(&mut self) -> LppoResult<crate::ast::MatchArm> {
        use crate::ast::MatchArm;

        // Parse pattern
        let pattern = self.parse_pattern()?;

        // Check for guard: if condition
        let guard = if self.lookahead == Token::If {
            self.advance()?;
            Some(self.parse_expression()?)
        } else {
            None
        };

        // Expect =>
        self.expect(Token::FatArrow)?;

        // Parse body expression or special statement-like expressions
        let body = if self.lookahead == Token::Out {
            // Handle "out ..." as a special expression
            self.advance()?; // consume 'out'

            // Parse expressions to output
            let mut exprs = Vec::new();
            loop {
                exprs.push(self.parse_expression()?);
                // For out in match arms, continue until we see comma followed by a pattern-like token
                // or no comma at all
                if self.lookahead != Token::Comma {
                    break;
                }
                // We have a comma - need to decide if it's part of out args or arm separator
                // Save position and look ahead
                self.advance()?; // consume comma

                // Check what follows the comma
                match &self.lookahead {
                    // These tokens clearly start a new pattern/arm
                    Token::Some
                    | Token::None
                    | Token::Ok
                    | Token::Err
                    | Token::Underscore
                    | Token::RBrace => {
                        // This comma was the arm separator
                        break;
                    }
                    // Identifier could be either - check context
                    Token::Identifier(_) => {
                        // Could be a variable in out or a pattern
                        // Simple heuristic: if we already have multiple exprs, likely end of out
                        // Otherwise, continue
                        if exprs.len() >= 2 {
                            break;
                        } else {
                            continue;
                        }
                    }
                    _ => {
                        // Continue parsing out arguments
                        continue;
                    }
                }
            }

            crate::ast::MatchArmBody::Emit(exprs)
        } else if self.lookahead == Token::Return {
            self.advance()?;
            let value = if matches!(
                self.lookahead,
                Token::Semicolon | Token::Comma | Token::RBrace | Token::Eof
            ) {
                None
            } else {
                Some(Box::new(self.parse_expression()?))
            };
            crate::ast::MatchArmBody::Expr(Expr::Return(value))
        } else {
            crate::ast::MatchArmBody::Expr(self.parse_expression()?)
        };

        Ok(MatchArm {
            pattern,
            guard,
            body,
        })
    }

    fn parse_pattern(&mut self) -> LppoResult<crate::ast::Pattern> {
        use crate::ast::Pattern;

        match self.lookahead.clone() {
            Token::Underscore => {
                self.advance()?;
                Ok(Pattern::Wildcard)
            }
            Token::Number(n) => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Int(n)))
            }
            Token::StringLiteral(text) => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Str(text)))
            }
            Token::CharLiteral(c) => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Char(c)))
            }
            Token::ByteLiteral(b) => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Byte(b)))
            }
            Token::Identifier(name) if name == "true" => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Bool(true)))
            }
            Token::Identifier(name) if name == "false" => {
                self.advance()?;
                Ok(Pattern::Literal(Expr::Bool(false)))
            }
            Token::Identifier(_) => {
                let name = match self.lookahead.clone() {
                    Token::Identifier(n) => n,
                    _ => unreachable!(),
                };
                self.advance()?;
                self.finish_pattern_name(name, String::new())
            }
            Token::LParen => {
                self.advance()?;
                let first = self.parse_pattern()?;
                if self.lookahead == Token::Comma {
                    let mut items = vec![first];
                    while self.lookahead == Token::Comma {
                        self.advance()?;
                        if self.lookahead == Token::RParen {
                            break;
                        }
                        items.push(self.parse_pattern()?);
                    }
                    self.expect(Token::RParen)?;
                    Ok(Pattern::Tuple(items))
                } else {
                    self.expect(Token::RParen)?;
                    Ok(first)
                }
            }
            tok if self.token_as_identifier(&tok).is_some() => {
                let name = self.token_as_identifier(&tok).unwrap();
                self.advance()?;
                self.finish_pattern_name(name, String::new())
            }
            _ => Err(LppoError::unexpected_token_at(
                "pattern",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            )),
        }
    }

    /// Complete a pattern that started with `name`, handling qualified
    /// variants (`Shape::Circle(x)`), struct patterns (`Point { x, y }`),
    /// tuple variants (`Some(x)`), bare `None`, and plain bindings.
    fn finish_pattern_name(
        &mut self,
        name: String,
        _unused: String,
    ) -> LppoResult<crate::ast::Pattern> {
        use crate::ast::Pattern;

        // Qualified enum variant: Enum::Variant or Enum::Variant(fields)
        if self.lookahead == Token::DoubleColon {
            self.advance()?;
            let variant = match self.token_as_identifier(&self.lookahead.clone()) {
                Some(v) => {
                    self.advance()?;
                    v
                }
                None => {
                    return Err(LppoError::unexpected_token_at(
                        "enum variant",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ))
                }
            };
            let fields = if self.lookahead == Token::LParen {
                self.parse_pattern_fields()?
            } else {
                Vec::new()
            };
            return Ok(Pattern::EnumVariant {
                enum_name: name,
                variant,
                fields,
            });
        }

        // Struct pattern: Point { x, y }
        if self.lookahead == Token::LBrace {
            self.advance()?;
            let mut fields = Vec::new();
            while self.lookahead != Token::RBrace && self.lookahead != Token::Eof {
                let field = match self.token_as_identifier(&self.lookahead.clone()) {
                    Some(f) => {
                        self.advance()?;
                        f
                    }
                    None => {
                        return Err(LppoError::unexpected_token_at(
                            "field name",
                            &format!("{:?}", self.lookahead),
                            self.position.clone(),
                        ))
                    }
                };
                let pat = if self.lookahead == Token::Colon {
                    self.advance()?;
                    self.parse_pattern()?
                } else {
                    Pattern::Variable(field.clone())
                };
                fields.push((field, pat));
                if self.lookahead == Token::Comma {
                    self.advance()?;
                }
            }
            self.expect(Token::RBrace)?;
            return Ok(Pattern::Struct { name, fields });
        }

        // Tuple-style variant or call-like pattern: Some(x)
        if self.lookahead == Token::LParen {
            let fields = self.parse_pattern_fields()?;
            return Ok(Pattern::EnumVariant {
                enum_name: String::new(),
                variant: name,
                fields,
            });
        }

        // Bare `None` is the Option::None variant; everything else binds.
        if name == "None" {
            return Ok(Pattern::EnumVariant {
                enum_name: "Option".to_string(),
                variant: "None".to_string(),
                fields: Vec::new(),
            });
        }

        Ok(Pattern::Variable(name))
    }

    fn parse_pattern_fields(&mut self) -> LppoResult<Vec<crate::ast::Pattern>> {
        self.expect(Token::LParen)?;
        let mut fields = Vec::new();
        if self.lookahead != Token::RParen {
            loop {
                fields.push(self.parse_pattern()?);
                if self.lookahead == Token::Comma {
                    self.advance()?;
                } else {
                    break;
                }
            }
        }
        self.expect(Token::RParen)?;
        Ok(fields)
    }

    fn parse_statement(&mut self) -> LppoResult<Statement> {
        match self.lookahead.clone() {
            Token::Let => self.parse_let(),
            Token::Out => self.parse_emit(),
            Token::Input => self.parse_input(),
            Token::Call => self.parse_call(),
            Token::If => self.parse_if(),
            Token::Const => self.parse_const(),
            Token::At => {
                // Loop hint attributes preceding a loop statement.
                let parsed_hints = self.parse_loop_hints()?;
                match self.lookahead.clone() {
                    Token::While => {
                        let mut stmt = self.parse_while()?;
                        if let Statement::While { ref mut hints, .. } = stmt {
                            *hints = parsed_hints;
                        }
                        return Ok(stmt);
                    }
                    Token::For => {
                        let mut stmt = self.parse_for()?;
                        if let Statement::For { ref mut hints, .. } = stmt {
                            *hints = parsed_hints;
                        }
                        return Ok(stmt);
                    }
                    Token::Loop => {
                        let mut stmt = self.parse_loop()?;
                        if let Statement::Loop { ref mut hints, .. } = stmt {
                            *hints = parsed_hints;
                        }
                        return Ok(stmt);
                    }
                    _ => {
                        return Err(LppoError::unexpected_token_at(
                            "loop statement after @ hint",
                            &format!("{:?}", self.lookahead),
                            self.position.clone(),
                        ))
                    }
                }
            }
            Token::While => self.parse_while(),
            Token::For => self.parse_for(),
            Token::Loop => self.parse_loop(),
            Token::Spawn => self.parse_spawn(),
            Token::Pause => {
                self.advance()?; // consume 'pause'
                let mut prompt: Option<Expr> = None;
                let mut timeout_ms: Option<Expr> = None;
                let mut until: Option<Expr> = None;
                let mut assign_to: Option<String> = None;
                let mut on_mismatch: Option<Expr> = None;
                let mut on_timeout: Option<Expr> = None;
                let mut is_async: bool = false;

                // If next token is a brace, parse a block of clauses each terminated by ';'
                if self.lookahead == Token::LBrace {
                    self.advance()?; // consume '{'
                    while self.lookahead != Token::RBrace {
                        if self.lookahead == Token::With {
                            self.advance()?; // consume 'with'
                            prompt = Some(self.parse_expression()?);
                            self.expect(Token::Semicolon)?;
                            continue;
                        }
                        if self.lookahead == Token::Until {
                            self.advance()?; // consume 'until'
                            until = Some(self.parse_expression()?);
                            self.expect(Token::Semicolon)?;
                            continue;
                        }

                        if let Some(name) = self.token_as_identifier(&self.lookahead.clone()) {
                            match name.as_str() {
                                "timeout" => {
                                    self.advance()?; // consume 'timeout'
                                    timeout_ms = Some(self.parse_expression()?);
                                    self.expect(Token::Semicolon)?;
                                    continue;
                                }
                                "assign" | "assign_to" => {
                                    self.advance()?; // consume 'assign' or 'assign_to'
                                    let ident = self.parse_name("variable name for assign")?;
                                    // allow optional type annotation after the variable name: ': Type'
                                    if self.lookahead == Token::Colon {
                                        self.advance()?;
                                        let _typ = self.parse_type()?; // ignore the type here
                                    }
                                    assign_to = Some(ident);
                                    self.expect(Token::Semicolon)?;
                                    continue;
                                }
                                "on_mismatch" => {
                                    self.advance()?; // consume on_mismatch
                                    on_mismatch = Some(self.parse_expression()?);
                                    self.expect(Token::Semicolon)?;
                                    continue;
                                }
                                "on_timeout" => {
                                    self.advance()?; // consume on_timeout
                                    on_timeout = Some(self.parse_expression()?);
                                    self.expect(Token::Semicolon)?;
                                    continue;
                                }
                                "async" => {
                                    self.advance()?; // consume 'async'
                                    is_async = true;
                                    self.expect(Token::Semicolon)?;
                                    continue;
                                }
                                _ => {
                                    return Err(LppoError::unexpected_token_at(
                                        "pause clause",
                                        &format!("{:?}", self.lookahead),
                                        self.position.clone(),
                                    ));
                                }
                            }
                        }

                        return Err(LppoError::unexpected_token_at(
                            "pause clause or '}'",
                            &format!("{:?}", self.lookahead),
                            self.position.clone(),
                        ));
                    }
                    self.expect(Token::RBrace)?;
                    Ok(Statement::Pause {
                        prompt,
                        timeout_ms,
                        until,
                        assign_to,
                        on_mismatch,
                        on_timeout,
                        is_async,
                    })
                } else {
                    // Single-line form: parse clauses until semicolon
                    loop {
                        match &self.lookahead {
                            Token::Semicolon => break,
                            Token::With => {
                                self.advance()?;
                                prompt = Some(self.parse_expression()?);
                            }
                            Token::Until => {
                                self.advance()?;
                                until = Some(self.parse_expression()?);
                            }
                            tok if self.token_as_identifier(tok).as_deref() == Some("timeout") => {
                                self.advance()?;
                                timeout_ms = Some(self.parse_expression()?);
                            }
                            tok if self.token_as_identifier(tok).as_deref() == Some("async") => {
                                self.advance()?;
                                is_async = true;
                            }
                            tok if matches!(
                                self.token_as_identifier(tok).as_deref(),
                                Some("assign") | Some("assign_to")
                            ) =>
                            {
                                self.advance()?;
                                let ident = self.parse_name("variable name for assign")?;
                                if self.lookahead == Token::Colon {
                                    self.advance()?;
                                    let _typ = self.parse_type()?;
                                }
                                assign_to = Some(ident);
                            }
                            tok if self.token_as_identifier(tok).as_deref()
                                == Some("on_mismatch") =>
                            {
                                self.advance()?;
                                on_mismatch = Some(self.parse_expression()?);
                            }
                            tok if self.token_as_identifier(tok).as_deref()
                                == Some("on_timeout") =>
                            {
                                self.advance()?;
                                on_timeout = Some(self.parse_expression()?);
                            }
                            _ => {
                                return Err(LppoError::unexpected_token_at(
                                    "pause clause or ';'",
                                    &format!("{:?}", self.lookahead),
                                    self.position.clone(),
                                ))
                            }
                        }
                    }
                    self.expect(Token::Semicolon)?;
                    Ok(Statement::Pause {
                        prompt,
                        timeout_ms,
                        until,
                        assign_to,
                        on_mismatch,
                        on_timeout,
                        is_async,
                    })
                }
            }
            Token::Break => {
                self.advance()?;
                self.expect(Token::Semicolon)?;
                Ok(Statement::Break)
            }
            Token::Continue => {
                self.advance()?;
                self.expect(Token::Semicolon)?;
                Ok(Statement::Continue)
            }
            Token::Return => self.parse_return(),
            Token::Throw => self.parse_throw(),
            Token::Try => self.parse_try(),
            Token::Parallel => self.parse_parallel(),
            Token::ParallelFor => self.parse_parallel_for(),
            Token::Alloc => self.parse_alloc(),
            Token::Dealloc => self.parse_dealloc(),
            Token::Move => self.parse_move(),
            Token::Copy => self.parse_copy(),
            Token::Scope => self.parse_scope(),
            Token::Unsafe => self.parse_unsafe_block(),
            Token::Mem => self.parse_mem_block(),
            Token::Eof | Token::RBrace => {
                Err(LppoError::unexpected_eof("statement or closing brace"))
            }
            Token::Match => {
                // Match expressions can be used as statements without semicolons
                let expr = self.parse_expression()?;
                // Semicolon is optional for match expressions
                if self.lookahead == Token::Semicolon {
                    self.advance()?;
                }
                Ok(Statement::ExprStatement(expr))
            }
            _ => {
                // Try to parse as expression statement or assignment
                // Parse the first expression/identifier
                let expr = self.parse_expression()?;

                // Check if this is an assignment (plain or compound)
                let is_assignment = matches!(
                    self.lookahead,
                    Token::Equals
                        | Token::PlusEq
                        | Token::MinusEq
                        | Token::StarEq
                        | Token::SlashEq
                        | Token::ModEq
                        | Token::PowerEq
                        | Token::AmpEq
                        | Token::PipeEq
                        | Token::CaretEq
                        | Token::LShiftEq
                        | Token::RShiftEq
                );

                if is_assignment {
                    let op = match self.lookahead.clone() {
                        Token::Equals => AssignmentOp::Assign,
                        Token::PlusEq => AssignmentOp::AddEq,
                        Token::MinusEq => AssignmentOp::SubEq,
                        Token::StarEq => AssignmentOp::MulEq,
                        Token::SlashEq => AssignmentOp::DivEq,
                        Token::ModEq => AssignmentOp::ModEq,
                        Token::PowerEq => AssignmentOp::PowEq,
                        Token::AmpEq => AssignmentOp::BitAndEq,
                        Token::PipeEq => AssignmentOp::BitOrEq,
                        Token::CaretEq => AssignmentOp::BitXorEq,
                        Token::LShiftEq => AssignmentOp::LShiftEq,
                        Token::RShiftEq => AssignmentOp::RShiftEq,
                        _ => unreachable!(),
                    };
                    // It's an assignment: var op= expr or arr[i] op= expr
                    self.advance()?; // consume the assignment token
                    let value = self.parse_expression()?;
                    self.expect(Token::Semicolon)?;

                    // Handle different assignment targets
                    match expr {
                        Expr::Var(name) => {
                            return Ok(Statement::Assignment {
                                target: name,
                                op,
                                value,
                            });
                        }
                        Expr::Index { target, index } => {
                            // Indexed assignment: arr[i] = value
                            // Store as a special indexed assignment statement
                            return Ok(Statement::IndexedAssignment {
                                target,
                                index,
                                value,
                            });
                        }
                        _ => {
                            // Other expressions can't be assigned to
                            return Err(LppoError::unexpected_token_at(
                                "valid assignment target",
                                "complex expression",
                                self.position.clone(),
                            ));
                        }
                    }
                }

                // Not an assignment, treat as expression statement
                self.expect(Token::Semicolon)?;
                Ok(Statement::ExprStatement(expr))
            }
        }
    }

    fn parse_alloc(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Alloc)?;
        self.expect(Token::Less)?;
        let typ = self.parse_type()?;
        self.expect(Token::Greater)?;

        let var = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "variable name",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };

        // Parse on heap or stack
        self.expect(Token::On)?;
        let location = match &self.lookahead {
            Token::Heap => {
                self.advance()?;
                MemoryLocation::Heap
            }
            Token::Stack => {
                self.advance()?;
                MemoryLocation::Stack
            }
            _ => {
                return Err(LppoError::unexpected_token_at(
                    "heap or stack",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ));
            }
        };

        // Parse size expression
        self.expect(Token::LBracket)?;
        let size = self.parse_expression()?;
        self.expect(Token::RBracket)?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::Alloc {
            var,
            typ,
            location,
            size,
        })
    }

    fn parse_spawn(&mut self) -> LppoResult<Statement> {
        self.advance()?; // consume 'spawn'
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::Spawn { body, is_async: false })
    }

    fn parse_parallel_for(&mut self) -> LppoResult<Statement> {
        self.advance()?; // consume 'parallel_for'
        self.expect(Token::LParen)?;
        let start = self.parse_expression()?;
        self.expect(Token::Comma)?;
        let end = self.parse_expression()?;
        self.expect(Token::Comma)?;
        // Loop-variable closure: |var: Int64|
        self.expect(Token::Pipe)?;
        let var_name = match self.lookahead.clone() {
            Token::Identifier(n) => {
                self.advance()?;
                n
            }
            _ => {
                return Err(LppoError::unexpected_token_at(
                    "loop variable name",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ))
            }
        };
        let _var_typ = if self.lookahead == Token::Colon {
            self.advance()?;
            self.parse_type()?
        } else {
            TypeAnnotation::Int64
        };
        self.expect(Token::Pipe)?;
        // Body block
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        self.expect(Token::RParen)?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::ParallelFor {
            var: var_name,
            start: Box::new(start),
            end: Box::new(end),
            body,
        })
    }

    fn parse_generic_params(&mut self) -> LppoResult<Vec<String>> {
        let mut params = Vec::new();
        if self.lookahead == Token::Less {
            self.advance()?;
            loop {
                params.push(self.parse_name("generic parameter")?);
                if self.lookahead == Token::Comma {
                    self.advance()?;
                    continue;
                }
                break;
            }
            self.expect(Token::Greater)?;
        }
        Ok(params)
    }

    fn parse_parameter_list(&mut self) -> LppoResult<Vec<Parameter>> {
        let mut params = Vec::new();
        self.expect(Token::LParen)?;
        if self.lookahead != Token::RParen {
            loop {
                let name = self.parse_name("parameter name")?;
                // Explicit type annotation is REQUIRED for parameters
                if self.lookahead != Token::Colon {
                    return Err(LppoError::SyntaxError {
                        message: format!("missing type annotation for parameter '{}'", name),
                        location: Some(self.position.clone()),
                        suggestion: Some(format!("add a type annotation like ': Int64' or ': Str' after the parameter name")),
                    });
                }
                self.advance()?; // consume colon
                let typ = self.parse_type()?;
                let lifetime = if let Token::Lifetime(lt) = &self.lookahead {
                    let lt = lt.clone();
                    self.advance()?;
                    Some(lt)
                } else {
                    None
                };

                // Optional default value: : Type = expr
                let default = if self.lookahead == Token::Equals {
                    self.advance()?;
                    Some(self.parse_expression()?)
                } else {
                    None
                };

                params.push(Parameter {
                    name,
                    typ,
                    lifetime,
                    default,
                });
                if self.lookahead == Token::Comma {
                    self.advance()?;
                    continue;
                }
                break;
            }
        }
        self.expect(Token::RParen)?;
        Ok(params)
    }

    fn parse_name(&mut self, context: &str) -> LppoResult<String> {
        if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            Ok(n)
        } else {
            Err(LppoError::unexpected_token_at(
                context,
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ))
        }
    }

    fn skip_attributes(&mut self) -> LppoResult<()> {
        while self.lookahead == Token::Hash {
            self.advance()?;
            self.expect(Token::LBracket)?;
            let mut depth = 1;
            while depth > 0 {
                match self.lookahead {
                    Token::LBracket => {
                        depth += 1;
                        self.advance()?;
                    }
                    Token::RBracket => {
                        depth -= 1;
                        self.advance()?;
                    }
                    Token::Eof => {
                        return Err(LppoError::unexpected_eof("attribute list"));
                    }
                    _ => {
                        self.advance()?;
                    }
                }
            }
        }
        Ok(())
    }

    fn skip_where_clause(&mut self) -> LppoResult<()> {
        if self.lookahead == Token::Where {
            self.advance()?;
            // Skip until we hit '{' or other structural tokens
            while !matches!(
                self.lookahead,
                Token::LBrace | Token::Semicolon | Token::Eof
            ) {
                self.advance()?;
            }
        }
        Ok(())
    }

    fn type_to_string(&self, typ: &TypeAnnotation) -> String {
        match typ {
            TypeAnnotation::Int64 => "Int64".to_string(),
            TypeAnnotation::Bool => "Bool".to_string(),
            TypeAnnotation::Float => "Float".to_string(),
            TypeAnnotation::Str => "Str".to_string(),
            TypeAnnotation::Arr(inner) => format!("Arr<{}>", self.type_to_string(inner)),
            TypeAnnotation::Vector { elem, lanes } => {
                format!("Vector<{}, {}>", self.type_to_string(elem), lanes)
            }
            TypeAnnotation::Void => "Void".to_string(),
            TypeAnnotation::Ref(inner, lifetime) => {
                if let Some(lt) = lifetime {
                    format!("ref<'{}> {}", lt, self.type_to_string(inner))
                } else {
                    format!("ref {}", self.type_to_string(inner))
                }
            }
            TypeAnnotation::Own(inner) => format!("own {}", self.type_to_string(inner)),
            TypeAnnotation::Mut(inner) => format!("mut {}", self.type_to_string(inner)),
            TypeAnnotation::Custom(name) => name.clone(),
            TypeAnnotation::TypeParam(n) => n.clone(),
            TypeAnnotation::Generic(name, params) => {
                if params.is_empty() {
                    name.clone()
                } else {
                    let rendered: Vec<String> =
                        params.iter().map(|p| self.type_to_string(p)).collect();
                    format!("{}<{}>", name, rendered.join(", "))
                }
            }
            TypeAnnotation::Tuple(items) => {
                let rendered: Vec<String> = items.iter().map(|p| self.type_to_string(p)).collect();
                format!("({})", rendered.join(", "))
            }
            TypeAnnotation::Option(inner) => format!("Option<{}>", self.type_to_string(inner)),
            TypeAnnotation::Result(ok, err) => format!(
                "Result<{}, {}>",
                self.type_to_string(ok),
                self.type_to_string(err)
            ),
            TypeAnnotation::Map(k, v) => format!(
                "Map<{}, {}>",
                self.type_to_string(k),
                self.type_to_string(v)
            ),
            TypeAnnotation::Set(inner) => format!("Set<{}>", self.type_to_string(inner)),
            TypeAnnotation::Float32 => "Float32".to_string(),
            TypeAnnotation::Float64 => "Float64".to_string(),
            TypeAnnotation::Decimal => "Decimal".to_string(),
            TypeAnnotation::Char => "Char".to_string(),
            TypeAnnotation::Byte => "Byte".to_string(),
            TypeAnnotation::Fn { params, ret } => format!(
                "Fn({}) -> {}",
                params
                    .iter()
                    .map(|p| self.type_to_string(p))
                    .collect::<Vec<_>>()
                    .join(", "),
                self.type_to_string(ret)
            ),
        }
    }

    fn parse_dealloc(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Dealloc)?;
        let var = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "variable name",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Semicolon)?;
        Ok(Statement::Dealloc(var))
    }

    fn parse_move(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Move)?;
        let source = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "source variable",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Arrow)?; // ->
        let target = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "target variable",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Semicolon)?;
        Ok(Statement::Move { source, target })
    }

    fn parse_copy(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Copy)?;
        let source = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "source variable",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Arrow)?;
        let target = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "target variable",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Semicolon)?;
        Ok(Statement::Copy { source, target })
    }

    fn parse_scope(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Scope)?;
        let name = if let Token::Identifier(n) = &self.lookahead {
            let n = n.clone();
            self.advance()?;
            Some(n)
        } else {
            None
        };

        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;

        Ok(Statement::Scope { name, body })
    }

    fn parse_unsafe_block(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Unsafe)?;
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::Unsafe { body })
    }

    fn parse_mem_block(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Mem)?;
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::MemBlock { body })
    }

    fn parse_if(&mut self) -> LppoResult<Statement> {
        self.expect(Token::If)?;
        let cond = self.parse_expression()?;
        self.expect(Token::LBrace)?;
        let mut then_branch = Vec::new();
        while self.lookahead != Token::RBrace {
            then_branch.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;

        let mut elifs = Vec::new();
        while self.lookahead == Token::Elif {
            self.advance()?; // consume 'elif'
            let econd = self.parse_expression()?;
            self.expect(Token::LBrace)?;
            let mut estmts = Vec::new();
            while self.lookahead != Token::RBrace {
                estmts.push(self.parse_statement()?);
            }
            self.expect(Token::RBrace)?;
            elifs.push((econd, estmts));
        }

        let mut else_branch = None;
        if self.lookahead == Token::Else {
            self.advance()?;
            self.expect(Token::LBrace)?;
            let mut estmts = Vec::new();
            while self.lookahead != Token::RBrace {
                estmts.push(self.parse_statement()?);
            }
            self.expect(Token::RBrace)?;
            else_branch = Some(estmts);
        }

        Ok(Statement::If {
            cond,
            then_branch,
            elifs,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> LppoResult<Statement> {
        self.expect(Token::While)?;
        let hints = self.parse_loop_hints()?;
        let cond = self.parse_expression()?;
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::While { cond, body, hints })
    }

    fn parse_for(&mut self) -> LppoResult<Statement> {
        self.expect(Token::For)?;
        let hints = self.parse_loop_hints()?;
        let var = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "variable name",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };

        // Explicit type annotation is REQUIRED for loop variable
        if self.lookahead != Token::Colon {
            return Err(LppoError::SyntaxError {
                message: format!("missing type annotation for loop variable '{}'", var),
                location: Some(self.position.clone()),
                suggestion: Some(format!(
                    "add a type annotation like ': Int64' after the variable name"
                )),
            });
        }
        self.advance()?; // consume colon
        let typ = self.parse_type()?;

        self.expect(Token::In)?;
        let iterable = self.parse_expression()?;
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::For {
            var,
            typ,
            iterable,
            body,
            hints,
        })
    }

    fn parse_loop(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Loop)?;
        let hints = self.parse_loop_hints()?;
        self.expect(Token::LBrace)?;
        let mut body = Vec::new();
        while self.lookahead != Token::RBrace {
            body.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::Loop { body, hints })
    }

    /// Parse zero or more loop hint attributes (`@vectorize`, `@unroll(N)`).
    fn parse_loop_hints(&mut self) -> LppoResult<Vec<LoopHint>> {
        let mut hints = Vec::new();
        while self.lookahead == Token::At {
            self.advance()?; // consume '@'
            let name = match self.lookahead.clone() {
                Token::Identifier(n) => {
                    self.advance()?;
                    n
                }
                _ => {
                    return Err(LppoError::unexpected_token_at(
                        "hint name after '@'",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ))
                }
            };
            match name.as_str() {
                "vectorize" => hints.push(LoopHint::Vectorize),
                "unroll" => {
                    self.expect(Token::LParen)?;
                    let n = match self.lookahead.clone() {
                        Token::Number(v) => {
                            let v = v as usize;
                            self.advance()?;
                            v
                        }
                        _ => {
                            return Err(LppoError::unexpected_token_at(
                                "integer after @unroll(",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ))
                        }
                    };
                    self.expect(Token::RParen)?;
                    hints.push(LoopHint::Unroll(n));
                }
                _ => {
                    return Err(LppoError::unexpected_token_at(
                        "known hint (vectorize, unroll)",
                        &name,
                        self.position.clone(),
                    ))
                }
            }
        }
        Ok(hints)
    }

    /// Parse `const NAME: Type = value;` (compile-time constant).
    fn parse_const(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Const)?;
        let name = if let Token::Identifier(n) = self.lookahead.clone() {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "constant name",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };
        self.expect(Token::Colon)?;
        let typ = self.parse_type()?;
        self.expect(Token::Equals)?;
        let value = self.parse_expression()?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::ConstDecl { name, typ, value })
    }

    fn parse_return(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Return)?;
        if self.lookahead == Token::Semicolon {
            self.advance()?;
            Ok(Statement::Return(None))
        } else {
            let expr = self.parse_expression()?;
            let expr = self.parse_struct_init_suffix(expr)?;
            self.expect(Token::Semicolon)?;
            Ok(Statement::Return(Some(expr)))
        }
    }

    /// Parse a throw statement: `throw <expression>;`
    fn parse_throw(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Throw)?;
        let message = self.parse_expression()?;
        let message = self.parse_struct_init_suffix(message)?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::Throw { message })
    }

    /// Parse a try statement: `try { ... } catch (err) { ... } finally { ... }`
    /// Both `catch` and `finally` are optional.
    fn parse_try(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Try)?;
        self.expect(Token::LBrace)?;
        let mut try_block = Vec::new();
        while self.lookahead != Token::RBrace {
            try_block.push(self.parse_statement()?);
        }
        self.expect(Token::RBrace)?;

        let mut catch: Option<CatchClause> = None;
        if self.lookahead == Token::Catch {
            self.advance()?; // consume 'catch'
            let variable = if self.lookahead == Token::LParen {
                self.advance()?; // consume '('
                let var = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
                    self.advance()?;
                    n
                } else {
                    return Err(LppoError::unexpected_token_at(
                        "catch variable name",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                };
                self.expect(Token::RParen)?;
                Some(var)
            } else {
                None
            };
            self.expect(Token::LBrace)?;
            let mut body = Vec::new();
            while self.lookahead != Token::RBrace {
                body.push(self.parse_statement()?);
            }
            self.expect(Token::RBrace)?;
            catch = Some(CatchClause { variable, body });
        }

        let mut finally: Option<Vec<Statement>> = None;
        if self.lookahead == Token::Finally {
            self.advance()?; // consume 'finally'
            self.expect(Token::LBrace)?;
            let mut body = Vec::new();
            while self.lookahead != Token::RBrace {
                body.push(self.parse_statement()?);
            }
            self.expect(Token::RBrace)?;
            finally = Some(body);
        }

        Ok(Statement::Try {
            try_block,
            catch,
            finally,
        })
    }

    /// Parse struct init fields after a type name, e.g. `Point { x: 10, y: 20 }`.
    /// Caller must have already parsed the type name as Expr::Var(name).
    fn parse_struct_init_suffix(&mut self, expr: Expr) -> LppoResult<Expr> {
        if matches!(&expr, Expr::Var(_)) && self.lookahead == Token::LBrace {
            let struct_name = match expr {
                Expr::Var(name) => name,
                _ => unreachable!(),
            };
            self.parse_struct_init_fields(struct_name)
        } else {
            Ok(expr)
        }
    }

    fn parse_struct_init_fields(&mut self, struct_name: String) -> LppoResult<Expr> {
        self.expect(Token::LBrace)?;
        let mut fields = Vec::new();
        if self.lookahead != Token::RBrace {
            loop {
                let field_name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone())
                {
                    self.advance()?;
                    n
                } else {
                    return Err(LppoError::unexpected_token_at(
                        "field name",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                };
                self.expect(Token::Colon)?;
                let value = self.parse_expression()?;
                fields.push((field_name, value));
                if self.lookahead == Token::Comma {
                    self.advance()?;
                    if self.lookahead == Token::RBrace {
                        break;
                    }
                    continue;
                }
                break;
            }
        }
        self.expect(Token::RBrace)?;
        Ok(Expr::StructInit {
            name: struct_name,
            fields,
        })
    }

    fn parse_emit(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Out)?;
        let mut exprs = Vec::new();
        exprs.push(self.parse_expression()?);
        while self.lookahead == Token::Comma {
            self.advance()?; // consume comma
            exprs.push(self.parse_expression()?);
        }
        self.expect(Token::Semicolon)?;
        Ok(Statement::Emit(exprs))
    }

    fn parse_input(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Input)?;

        // Get variable name
        let var = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "variable name",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };

        // Expect colon and type
        self.expect(Token::Colon)?;
        let typ = self.parse_type()?;

        // Optional prompt with "with" keyword
        let prompt = if self.lookahead == Token::With {
            self.advance()?; // consume "with"
            Some(self.parse_expression()?)
        } else {
            None
        };

        self.expect(Token::Semicolon)?;
        Ok(Statement::Input { var, typ, prompt })
    }

    fn parse_let(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Let)?;

        // Check for mut keyword
        let is_mut = if self.lookahead == Token::Mut {
            self.advance()?;
            true
        } else {
            false
        };

        // Check for ownership qualifier (own, ref, borrow)
        let ownership = match &self.lookahead {
            Token::Own => {
                self.advance()?;
                OwnershipKind::Own
            }
            Token::Ref => {
                self.advance()?;
                OwnershipKind::Ref
            }
            Token::Borrow => {
                self.advance()?;
                OwnershipKind::Borrow
            }
            _ => OwnershipKind::Own, // default
        };

        let name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "identifier",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };

        // Explicit type annotation is REQUIRED
        if self.lookahead != Token::Colon {
            return Err(LppoError::SyntaxError {
                message: format!("missing type annotation for variable '{}'", name),
                location: Some(self.position.clone()),
                suggestion: Some(format!(
                    "add a type annotation like ': Int64' or ': Str' after the variable name"
                )),
            });
        }
        self.advance()?; // consume colon
        let typ = self.parse_type()?;

        // expect an equals token
        self.expect(Token::Equals)?;
        let expr = self.parse_expression()?;
        let expr = self.parse_struct_init_suffix(expr)?;
        self.expect(Token::Semicolon)?;
        Ok(Statement::Let {
            name,
            typ,
            expr,
            is_mut,
            ownership,
        })
    }

    fn parse_expression(&mut self) -> LppoResult<Expr> {
        self.parse_range()
    }

    /// Parse a range expression `start..end` (exclusive) or `start..=end`
    /// (inclusive). Range binds looser than additive/multiplicative operators.
    fn parse_range(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_or()?;
        while self.lookahead == Token::DoubleDot {
            self.advance()?;
            let inclusive = if self.lookahead == Token::Equals {
                self.advance()?;
                true
            } else {
                false
            };
            let rhs = self.parse_or()?;
            node = Expr::Range {
                start: Box::new(node),
                end: Box::new(rhs),
                inclusive,
            };
        }
        Ok(node)
    }

    fn parse_or(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_and()?;
        while self.lookahead == Token::Or {
            self.advance()?;
            let rhs = self.parse_and()?;
            node = Expr::BinaryOp {
                left: Box::new(node),
                op: BinaryOp::Or,
                right: Box::new(rhs),
            };
        }
        Ok(node)
    }

    fn parse_and(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_equality()?;
        while self.lookahead == Token::And {
            self.advance()?;
            let rhs = self.parse_equality()?;
            node = Expr::BinaryOp {
                left: Box::new(node),
                op: BinaryOp::And,
                right: Box::new(rhs),
            };
        }
        Ok(node)
    }

    fn parse_equality(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_add_sub()?;
        loop {
            match self.lookahead {
                Token::EqEq => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Eq,
                        right: Box::new(rhs),
                    };
                }
                Token::NotEq => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Ne,
                        right: Box::new(rhs),
                    };
                }
                Token::Less => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Lt,
                        right: Box::new(rhs),
                    };
                }
                Token::LessEq => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Le,
                        right: Box::new(rhs),
                    };
                }
                Token::Greater => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Gt,
                        right: Box::new(rhs),
                    };
                }
                Token::GreaterEq => {
                    self.advance()?;
                    let rhs = self.parse_add_sub()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Ge,
                        right: Box::new(rhs),
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_add_sub(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_mul_div()?;
        loop {
            match self.lookahead {
                Token::Plus => {
                    self.advance()?;
                    let rhs = self.parse_mul_div()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Add,
                        right: Box::new(rhs),
                    };
                }
                Token::Minus => {
                    self.advance()?;
                    let rhs = self.parse_mul_div()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Sub,
                        right: Box::new(rhs),
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_mul_div(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_power()?;
        loop {
            match self.lookahead {
                Token::Star => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Mul,
                        right: Box::new(rhs),
                    };
                }
                Token::Slash => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Div,
                        right: Box::new(rhs),
                    };
                }
                Token::Modulo => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::Mod,
                        right: Box::new(rhs),
                    };
                }
                Token::Amp => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::BitAnd,
                        right: Box::new(rhs),
                    };
                }
                Token::Pipe => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::BitOr,
                        right: Box::new(rhs),
                    };
                }
                Token::Caret => {
                    self.advance()?;
                    let rhs = self.parse_power()?;
                    node = Expr::BinaryOp {
                        left: Box::new(node),
                        op: BinaryOp::BitXor,
                        right: Box::new(rhs),
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_power(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_unary()?;
        if self.lookahead == Token::Power {
            self.advance()?;
            let rhs = self.parse_power()?; // right-associative
            node = Expr::BinaryOp {
                left: Box::new(node),
                op: BinaryOp::Pow,
                right: Box::new(rhs),
            };
        }
        Ok(node)
    }

    fn parse_unary(&mut self) -> LppoResult<Expr> {
        match self.lookahead.clone() {
            Token::Minus => {
                self.advance()?;
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand),
                })
            }
            Token::Not => {
                self.advance()?;
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Box::new(operand),
                })
            }
            Token::Tilde => {
                self.advance()?;
                let operand = self.parse_unary()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::BitNot,
                    operand: Box::new(operand),
                })
            }
            Token::Async => {
                self.advance()?; // consume 'async'
                self.expect(Token::LBrace)?;
                let body = self.parse_expression()?;
                self.expect(Token::RBrace)?;
                Ok(Expr::Async {
                    body: Box::new(body),
                })
            }
            Token::Spawn => {
                self.advance()?; // consume 'spawn'
                self.expect(Token::LBrace)?;
                let body = self.parse_expression()?;
                self.expect(Token::RBrace)?;
                Ok(Expr::Spawn {
                    body: Box::new(body),
                })
            }
            Token::Ref => {
                self.advance()?;
                let is_mut = if self.lookahead == Token::Mut {
                    self.advance()?;
                    true
                } else {
                    false
                };
                let lifetime = if let Token::Lifetime(lt) = &self.lookahead {
                    let lt = lt.clone();
                    self.advance()?;
                    Some(lt)
                } else {
                    None
                };
                let target = self.parse_unary()?;
                Ok(Expr::Ref {
                    target: Box::new(target),
                    lifetime,
                    is_mut,
                })
            }
            Token::Deref => {
                self.advance()?;
                let operand = self.parse_unary()?;
                Ok(Expr::Deref(Box::new(operand)))
            }
            Token::Borrow => {
                self.advance()?;
                let lifetime = if let Token::Lifetime(lt) = &self.lookahead {
                    let lt = lt.clone();
                    self.advance()?;
                    Some(lt)
                } else {
                    None
                };
                let target = self.parse_unary()?;
                Ok(Expr::Borrow {
                    target: Box::new(target),
                    lifetime,
                })
            }
            Token::Await => {
                self.advance()?;
                let expr = self.parse_unary()?;
                Ok(Expr::Await(Box::new(expr)))
            }
            Token::SizeOf => {
                self.advance()?;
                self.expect(Token::Less)?;
                let typ = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(Expr::SizeOf(typ))
            }
            Token::AlignOf => {
                self.advance()?;
                self.expect(Token::Less)?;
                let typ = self.parse_type()?;
                self.expect(Token::Greater)?;
                Ok(Expr::AlignOf(typ))
            }
            Token::Cast => {
                self.advance()?;
                self.expect(Token::Less)?;
                let to_type = self.parse_type()?;
                self.expect(Token::Greater)?;
                self.expect(Token::LParen)?;
                let expr = self.parse_expression()?;
                self.expect(Token::RParen)?;
                Ok(Expr::Cast {
                    expr: Box::new(expr),
                    to_type,
                })
            }
            _ => self.parse_postfix(),
        }
    }

    /// Parse an operand for absolute value `| expr |`. Handles unary operators
    /// and primary expressions but stops before consuming '|' as bitwise-OR,
    /// so a standalone `|` remains as the closing delimiter.
    fn parse_abs_operand(&mut self) -> LppoResult<Expr> {
        match self.lookahead.clone() {
            Token::Minus => {
                self.advance()?;
                let operand = self.parse_abs_operand()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand),
                })
            }
            Token::Not => {
                self.advance()?;
                let operand = self.parse_abs_operand()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Box::new(operand),
                })
            }
            Token::Tilde => {
                self.advance()?;
                let operand = self.parse_abs_operand()?;
                Ok(Expr::UnaryOp {
                    op: UnaryOp::BitNot,
                    operand: Box::new(operand),
                })
            }
            Token::LParen => {
                self.advance()?;
                let expr = self.parse_expression()?;
                self.expect(Token::RParen)?;
                Ok(expr)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_postfix(&mut self) -> LppoResult<Expr> {
        let mut node = self.parse_primary()?;
        loop {
            match self.lookahead {
                Token::LBracket => {
                    self.advance()?;
                    let index = self.parse_expression()?;
                    self.expect(Token::RBracket)?;
                    node = Expr::Index {
                        target: Box::new(node),
                        index: Box::new(index),
                    };
                }
                Token::Dot => {
                    self.advance()?;
                    let name = match self.lookahead.clone() {
                        Token::Identifier(n) => {
                            self.advance()?;
                            n
                        }
                        Token::Insert => {
                            self.advance()?;
                            "insert".to_string()
                        }
                        _ if self.token_as_identifier(&self.lookahead.clone()).is_some() => {
                            let name = self.token_as_identifier(&self.lookahead.clone()).unwrap();
                            self.advance()?;
                            name
                        }
                        _ => {
                            return Err(LppoError::unexpected_token_at(
                                "field or method name",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        }
                    };
                    // check if it's a method call
                    if self.lookahead == Token::LParen {
                        self.advance()?;
                        let mut args = Vec::new();
                        if self.lookahead != Token::RParen {
                            loop {
                                args.push(self.parse_expression()?);
                                if self.lookahead == Token::Comma {
                                    self.advance()?;
                                    continue;
                                }
                                break;
                            }
                        }
                        self.expect(Token::RParen)?;
                        node = Expr::MethodCall {
                            target: Box::new(node),
                            method: name,
                            args,
                        };
                    } else {
                        node = Expr::FieldAccess {
                            target: Box::new(node),
                            field: name,
                        };
                    }
                }
                Token::Less => {
                    // Could be CUDA kernel launch (<<<), generic function call (func<T>(...)),
                    // or a comparison operator. We'll conservatively detect CUDA or generic
                    // only when a lookahead scan confirms the pattern; otherwise treat as
                    // a binary comparison and let higher-level parser handle it.

                    // Only identifiers or qualified names can be function names
                    let is_function_name = matches!(node, Expr::Var(_) | Expr::QualifiedVar(_));
                    if !is_function_name {
                        break;
                    }

                    // Use a cloned lexer to scan ahead without consuming parser state.
                    let mut cloned = self.lexer.clone();

                    // First token from cloned should be the '<' we currently see
                    let first = cloned.next_token()?;
                    if first != Token::Less {
                        // Unexpected -- don't treat as generic
                        break;
                    }

                    // Peek second token
                    let second = cloned.next_token()?;
                    if second == Token::Less {
                        // Potential CUDA. Check third token
                        let third = cloned.next_token()?;
                        if third == Token::Less {
                            // Confirmed CUDA '<<<' pattern: consume from real lexer and handle
                            // by advancing parser normally and parsing the CUDA args.
                            self.advance()?; // consume '<'
                            self.advance()?; // consume second '<'
                            self.advance()?; // consume third '<'

                            // Parse grid and block parameters
                            let _grid = self.parse_expression()?;
                            self.expect(Token::Comma)?;
                            let _block = self.parse_expression()?;

                            // Expect three > tokens
                            self.expect(Token::Greater)?;
                            self.expect(Token::Greater)?;
                            self.expect(Token::Greater)?;

                            // Now parse the regular function call
                            self.expect(Token::LParen)?;
                            let mut args = Vec::new();
                            if self.lookahead != Token::RParen {
                                loop {
                                    args.push(self.parse_expression()?);
                                    if self.lookahead == Token::Comma {
                                        self.advance()?;
                                        continue;
                                    }
                                    break;
                                }
                            }
                            self.expect(Token::RParen)?;

                            node = Expr::Call {
                                func: Box::new(node),
                                args,
                            };
                            continue;
                        } else {
                            // << but not <<< -> treat as not generic; fall through to binary handling
                            break;
                        }
                    }

                    // For single '<', scan until a matching '>' and then see if a '(' follows;
                    // if so, treat as generic func call, otherwise treat as comparison.
                    let mut depth = 1usize;
                    loop {
                        let t = cloned.next_token()?;
                        match t {
                            Token::Less => depth += 1,
                            Token::Greater => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    // peek next token after '>'
                                    let after = cloned.next_token()?;
                                    if after == Token::LParen {
                                        // confirmed generic pattern: consume real tokens and parse normally
                                        // consume the initial '<' in real lexer
                                        self.advance()?; // consume '<'
                                                         // now consume until and including matching '>' using real lexer
                                        let mut real_depth = 1usize;
                                        while real_depth > 0 {
                                            self.advance()?;
                                            match self.lookahead {
                                                Token::Less => real_depth += 1,
                                                Token::Greater => real_depth -= 1,
                                                Token::Eof => {
                                                    return Err(LppoError::unexpected_eof(
                                                        "matching >",
                                                    ))
                                                }
                                                _ => {}
                                            }
                                        }
                                        // Now expect '(' and parse call args
                                        self.expect(Token::LParen)?;
                                        let mut args = Vec::new();
                                        if self.lookahead != Token::RParen {
                                            loop {
                                                args.push(self.parse_expression()?);
                                                if self.lookahead == Token::Comma {
                                                    self.advance()?;
                                                    continue;
                                                }
                                                break;
                                            }
                                        }
                                        self.expect(Token::RParen)?;
                                        node = Expr::Call {
                                            func: Box::new(node),
                                            args,
                                        };
                                    }
                                    // whether generic or not, we're done scanning
                                    break;
                                }
                            }
                            Token::Eof => break,
                            _ => {}
                        }
                    }
                    // If we didn't detect a generic or CUDA pattern, fallthrough so that
                    // the comparison '<' will be handled by higher-precedence parser.
                    break;
                }
                Token::LParen => {
                    // Function call: func(args) or Type::new()
                    self.advance()?;
                    let mut args = Vec::new();
                    if self.lookahead != Token::RParen {
                        loop {
                            args.push(self.parse_expression()?);
                            if self.lookahead == Token::Comma {
                                self.advance()?;
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect(Token::RParen)?;
                    node = Self::make_call_or_variant(node, args);
                }
                Token::Question => {
                    // Error propagation operator: expr?
                    self.advance()?;
                    // For now, just treat as identity (no-op)
                    // In a real implementation, would check for Result type and propagate errors
                    // Keep node unchanged
                }
                _ => break,
            }
        }
        Ok(node)
    }

    /// A single-segment qualified name whose segment is capitalised names an
    /// enum variant (`Color::Red`); module paths are lowercase (`math::add`).
    fn qualified_to_expr(path: Vec<String>, name: String) -> Expr {
        if path.len() == 1 && path[0].chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
            return Expr::EnumVariant {
                enum_name: path[0].clone(),
                variant: name,
                args: Vec::new(),
            };
        }
        Expr::QualifiedVar(QualifiedName { path, name })
    }

    /// `Some(x)` / `Ok(x)` / `Err(x)` / `Some` become enum variant values;
    /// everything else stays a normal call.
    fn make_call_or_variant(func: Expr, args: Vec<Expr>) -> Expr {
        let variant = match &func {
            Expr::Var(name) => match name.as_str() {
                "Some" => Some(("Option", "Some")),
                "None" => Some(("Option", "None")),
                "Ok" => Some(("Result", "Ok")),
                "Err" => Some(("Result", "Err")),
                _ => None,
            },
            // `Color::Red(1, 2)` produced above as a bare variant.
            Expr::EnumVariant {
                enum_name, variant, ..
            } => {
                return Expr::EnumVariant {
                    enum_name: enum_name.clone(),
                    variant: variant.clone(),
                    args,
                }
            }
            _ => None,
        };
        match variant {
            Some((enum_name, name)) => Expr::EnumVariant {
                enum_name: enum_name.to_string(),
                variant: name.to_string(),
                args,
            },
            None => Expr::Call {
                func: Box::new(func),
                args,
            },
        }
    }

    fn parse_primary(&mut self) -> LppoResult<Expr> {
        match self.lookahead.clone() {
            Token::Number(n) => {
                self.advance()?;
                Ok(Expr::Int(n))
            }
            Token::FloatLiteral(f) => {
                self.advance()?;
                Ok(Expr::Float(f))
            }
            Token::DecimalLiteral(s) => {
                self.advance()?;
                // Strip the trailing 'd' suffix for storage
                let digits = s.trim_end_matches('d').to_string();
                Ok(Expr::Decimal(digits))
            }
            Token::CharLiteral(c) => {
                self.advance()?;
                Ok(Expr::Char(c))
            }
            Token::ByteLiteral(b) => {
                self.advance()?;
                Ok(Expr::Byte(b))
            }
            Token::StringLiteral(s) => {
                self.advance()?;
                Ok(Expr::Str(s))
            }
            Token::Identifier(name) if name == "true" => {
                self.advance()?;
                Ok(Expr::Bool(true))
            }
            Token::Identifier(name) if name == "false" => {
                self.advance()?;
                Ok(Expr::Bool(false))
            }
            Token::Identifier(name) => {
                let saved_name = name.clone();
                self.advance()?; // consume identifier

                // Raw machine memory access: read(addr) / write(addr, value)
                if (saved_name == "read" || saved_name == "write")
                    && self.lookahead == Token::LParen
                {
                    self.advance()?; // consume '('
                    let addr = self.parse_expression()?;
                    if saved_name == "read" {
                        self.expect(Token::RParen)?;
                        return Ok(Expr::MemRead(Box::new(addr)));
                    }
                    self.expect(Token::Comma)?;
                    let value = self.parse_expression()?;
                    self.expect(Token::RParen)?;
                    return Ok(Expr::MemWrite {
                        addr: Box::new(addr),
                        value: Box::new(value),
                    });
                }

                // Check if this is a macro call: identifier![...]
                if saved_name == "vec" && self.lookahead == Token::Bang {
                    self.advance()?; // consume '!'
                    self.expect(Token::LBracket)?;

                    // Parse array elements
                    let mut elements = Vec::new();
                    if self.lookahead != Token::RBracket {
                        loop {
                            elements.push(self.parse_expression()?);
                            if self.lookahead == Token::Comma {
                                self.advance()?;
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect(Token::RBracket)?;
                    // Return array - runtime will treat it as Vec
                    return Ok(Expr::Array(elements));
                }

                // Check if this is a qualified name (we already consumed the first identifier)
                // We need to back up and reparse
                // For simplicity, handle common cases
                if self.lookahead == Token::DoubleColon {
                    // It's a qualified name, need to parse rest of path
                    let mut path = Vec::new();
                    let mut name = saved_name;

                    while self.lookahead == Token::DoubleColon {
                        path.push(name);
                        self.advance()?; // consume ::

                        name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
                            self.advance()?;
                            n
                        } else {
                            return Err(LppoError::unexpected_token_at(
                                "identifier after ::",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        };
                    }

                    if path.is_empty() {
                        Ok(Expr::Var(name))
                    } else {
                        Ok(Self::qualified_to_expr(path, name))
                    }
                } else if saved_name == "None" {
                    Ok(Expr::EnumVariant {
                        enum_name: "Option".to_string(),
                        variant: "None".to_string(),
                        args: Vec::new(),
                    })
                } else {
                    // Simple identifier
                    Ok(Expr::Var(saved_name))
                }
            }
            Token::LParen => {
                self.advance()?;
                let first = self.parse_expression()?;
                if self.lookahead == Token::Comma {
                    let mut items = vec![first];
                    let mut trailing = false;
                    while self.lookahead == Token::Comma {
                        self.advance()?;
                        if self.lookahead == Token::RParen {
                            trailing = true;
                            break;
                        }
                        items.push(self.parse_expression()?);
                    }
                    self.expect(Token::RParen)?;
                    let _ = trailing;
                    Ok(Expr::Tuple(items))
                } else {
                    self.expect(Token::RParen)?;
                    Ok(first)
                }
            }
            Token::LBracket => {
                self.advance()?;
                let mut elements = Vec::new();
                if self.lookahead != Token::RBracket {
                    loop {
                        elements.push(self.parse_expression()?);
                        if self.lookahead == Token::Comma {
                            self.advance()?;
                            continue;
                        }
                        break;
                    }
                }
                self.expect(Token::RBracket)?;
                Ok(Expr::Array(elements))
            }
            // Handle type tokens as identifiers in expression context (e.g., HashMap::new())
            tok if self.token_as_identifier(&tok).is_some() => {
                let saved_name = self.token_as_identifier(&tok).unwrap();
                self.advance()?;

                // Check if this is a qualified name with ::
                if self.lookahead == Token::DoubleColon {
                    let mut path = Vec::new();
                    let mut name = saved_name;

                    while self.lookahead == Token::DoubleColon {
                        path.push(name);
                        self.advance()?; // consume ::

                        name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
                            self.advance()?;
                            n
                        } else {
                            return Err(LppoError::unexpected_token_at(
                                "identifier after ::",
                                &format!("{:?}", self.lookahead),
                                self.position.clone(),
                            ));
                        };
                    }

                    if path.is_empty() {
                        Ok(Expr::Var(name))
                    } else {
                        Ok(Self::qualified_to_expr(path, name))
                    }
                } else if saved_name == "None" {
                    Ok(Expr::EnumVariant {
                        enum_name: "Option".to_string(),
                        variant: "None".to_string(),
                        args: Vec::new(),
                    })
                } else {
                    // Simple identifier
                    Ok(Expr::Var(saved_name))
                }
            }
            Token::Pipe => {
                // Could be absolute value |expr| or closure |params| body.
                // Disambiguate by peeking the token after the next identifier:
                //  - || ...  -> closure with empty params
                //  - id : ... / id -> ... / id { ... -> closure with typed param
                //  - anything else -> absolute value | expr |
                self.advance()?; // consume opening |
                let is_closure = match self.lookahead.clone() {
                    Token::Pipe => true,
                    Token::Identifier(_) => {
                        // self.lexer is positioned right after the identifier in lookahead.
                        let mut cloned = self.lexer.clone();
                        let next_after = cloned.next_token().unwrap_or(Token::Eof);
                        matches!(next_after, Token::Colon | Token::Arrow | Token::LBrace)
                    }
                    _ => false,
                };
                if !is_closure {
                    // Absolute value: | expr |
                    let operand = self.parse_abs_operand()?;
                    self.expect(Token::Pipe)?;
                    return Ok(Expr::UnaryOp {
                        op: UnaryOp::Abs,
                        operand: Box::new(operand),
                    });
                }
                let mut params = Vec::new();
                if self.lookahead != Token::Pipe {
                    loop {
                        let name = match self.lookahead.clone() {
                            Token::Identifier(n) => {
                                self.advance()?;
                                n
                            }
                            _ => {
                                return Err(LppoError::unexpected_token_at(
                                    "parameter name",
                                    &format!("{:?}", self.lookahead),
                                    self.position.clone(),
                                ));
                            }
                        };

                        // Expect type annotation: x: Int64
                        self.expect(Token::Colon)?;
                        let typ = self.parse_type()?;

                        // Optional default value: x: Int64 = 10
                        let default = if self.lookahead == Token::Equals {
                            self.advance()?;
                            Some(self.parse_expression()?)
                        } else {
                            None
                        };

                        params.push(Parameter {
                            name,
                            typ,
                            lifetime: None,
                            default,
                        });

                        if self.lookahead == Token::Comma {
                            self.advance()?;
                        } else {
                            break;
                        }
                    }
                }

                self.expect(Token::Pipe)?; // closing |

                // Check for optional return type: -> Type
                let return_type = if self.lookahead == Token::Arrow {
                    self.advance()?;
                    Some(self.parse_type()?)
                } else {
                    None
                };

                // Parse body: either { statements } or expression
                let body = if self.lookahead == Token::LBrace {
                    self.advance()?;
                    // For now, parse as a single return expression
                    // A full implementation would parse statements
                    if self.lookahead == Token::Return {
                        self.advance()?;
                        let expr = self.parse_expression()?;
                        self.expect(Token::Semicolon)?;
                        self.expect(Token::RBrace)?;
                        Box::new(expr)
                    } else {
                        // Try to parse as expression
                        let expr = self.parse_expression()?;
                        if self.lookahead == Token::Semicolon {
                            self.advance()?;
                        }
                        self.expect(Token::RBrace)?;
                        Box::new(expr)
                    }
                } else {
                    // Simple expression body
                    Box::new(self.parse_expression()?)
                };

                Ok(Expr::Closure {
                    params,
                    return_type,
                    body,
                })
            }
            Token::Match => {
                // Match expression: match expr { arms }
                self.advance()?; // consume 'match'
                let expr = Box::new(self.parse_expression()?);
                self.expect(Token::LBrace)?;

                let mut arms = Vec::new();
                while self.lookahead != Token::RBrace {
                    let arm = self.parse_match_arm()?;
                    arms.push(arm);

                    // Match arms are separated by commas
                    if self.lookahead == Token::Comma {
                        self.advance()?;
                    }
                }

                self.expect(Token::RBrace)?;

                Ok(Expr::MatchExpr { expr, arms })
            }
            Token::Handle => {
                // Handle expression: handle expr with Type { handlers }
                self.advance()?; // consume 'handle'
                let expr = Box::new(self.parse_expression()?);
                self.expect(Token::With)?;

                // Parse handler type: State<I64> or similar
                let handler_type = self.parse_type()?;

                self.expect(Token::LBrace)?;
                let mut handlers = Vec::new();

                while self.lookahead != Token::RBrace {
                    // Parse handler: name = expr or name() => expr or name(params) => expr
                    let handler_name = self.parse_name("handler name")?;

                    // Check if it's a function-style handler: name(...) => expr
                    if self.lookahead == Token::LParen {
                        self.advance()?; // consume '('
                                         // Skip parameters for now - consume until )
                        let mut depth = 1;
                        while depth > 0 && self.lookahead != Token::Eof {
                            match self.lookahead {
                                Token::LParen => {
                                    depth += 1;
                                    self.advance()?;
                                }
                                Token::RParen => {
                                    depth -= 1;
                                    if depth > 0 {
                                        self.advance()?;
                                    }
                                }
                                _ => {
                                    self.advance()?;
                                }
                            }
                        }
                        self.expect(Token::RParen)?; // consume final ')'
                        self.expect(Token::FatArrow)?; // expect '=>'

                        // Parse handler body - could be block or expression
                        let handler_body = if self.lookahead == Token::LBrace {
                            self.advance()?; // consume '{'
                                             // For now, just collect as dummy Int(0) since we're not fully evaluating handlers
                                             // A real implementation would collect statements
                            while self.lookahead != Token::RBrace && self.lookahead != Token::Eof {
                                self.advance()?;
                            }
                            self.expect(Token::RBrace)?;
                            Box::new(Expr::Int(0))
                        } else {
                            Box::new(self.parse_expression()?)
                        };
                        handlers.push((handler_name, handler_body));
                    } else {
                        // Simple assignment style: name = expr
                        self.expect(Token::Equals)?;
                        let handler_body = Box::new(self.parse_expression()?);
                        handlers.push((handler_name, handler_body));
                    }

                    // Handlers are separated by commas
                    if self.lookahead == Token::Comma {
                        self.advance()?;
                    } else if self.lookahead != Token::RBrace {
                        break; // Exit if no comma and not at closing brace
                    }
                }

                self.expect(Token::RBrace)?;

                Ok(Expr::Handle {
                    expr,
                    handler_type,
                    handlers,
                })
            }
            Token::FStringLiteral(raw) => {
                self.advance()?; // consume the f-string token
                let parts = Parser::parse_fstring_content(&raw)?;
                Ok(Expr::FString { parts })
            }
            _ => Err(LppoError::unexpected_token_at(
                "expression",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            )),
        }
    }

    /// Parse the raw contents of an `f"..."` literal into a sequence of fragments.
    /// Handles `{{`/`}}` escapes, backslash escapes (`\n`, `\t`, ...), and
    /// `{expr}` interpolations (brace-depth matched, string-literal aware).
    fn parse_fstring_content(raw: &str) -> LppoResult<Vec<FStringPart>> {
        let chars: Vec<char> = raw.chars().collect();
        let mut i = 0usize;
        let mut parts: Vec<FStringPart> = Vec::new();
        let mut lit = String::new();
        while i < chars.len() {
            let c = chars[i];
            if c == '{' && i + 1 < chars.len() && chars[i + 1] == '{' {
                if !lit.is_empty() {
                    parts.push(FStringPart::Literal(std::mem::take(&mut lit)));
                }
                lit.push('{');
                i += 2;
                continue;
            }
            if c == '}' && i + 1 < chars.len() && chars[i + 1] == '}' {
                if !lit.is_empty() {
                    parts.push(FStringPart::Literal(std::mem::take(&mut lit)));
                }
                lit.push('}');
                i += 2;
                continue;
            }
            if c == '{' {
                if !lit.is_empty() {
                    parts.push(FStringPart::Literal(std::mem::take(&mut lit)));
                }
                // Scan to the matching closing brace, tracking nesting and string
                // literals so braces inside `"..."` do not terminate early.
                let mut depth = 1i64;
                let mut j = i + 1;
                let mut in_string = false;
                let mut escaped = false;
                let mut end = None;
                while j < chars.len() {
                    let c2 = chars[j];
                    if escaped {
                        escaped = false;
                    } else if c2 == '\\' {
                        escaped = true;
                    } else if in_string {
                        if c2 == '"' {
                            in_string = false;
                        }
                    } else if c2 == '"' {
                        in_string = true;
                    } else if c2 == '{' {
                        depth += 1;
                    } else if c2 == '}' {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(j);
                            break;
                        }
                    }
                    j += 1;
                }
                let end = end.ok_or_else(|| {
                    LppoError::type_error("unterminated expression in f-string".to_string())
                })?;
                let inner: String = chars[i + 1..end].iter().collect();
                let mut sub = Parser::new(&inner)?;
                let expr = sub.parse_expression()?;
                if sub.lookahead != Token::Eof {
                    return Err(LppoError::type_error(format!(
                        "invalid expression in f-string: {inner}"
                    )));
                }
                parts.push(FStringPart::Expr(expr));
                i = end + 1;
                continue;
            }
            if c == '\\' && i + 1 < chars.len() {
                let esc = chars[i + 1];
                let rep = match esc {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '\\' => '\\',
                    '"' => '"',
                    '{' => '{',
                    '}' => '}',
                    _ => esc,
                };
                lit.push(rep);
                i += 2;
                continue;
            }
            if c == '}' {
                lit.push('}');
                i += 1;
                continue;
            }
            lit.push(c);
            i += 1;
        }
        if !lit.is_empty() {
            parts.push(FStringPart::Literal(lit));
        }
        Ok(parts)
    }

    fn parse_call(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Call)?;

        // Parse qualified name (module::submodule::procedure)
        let qualified_name = self.parse_qualified_name()?;

        // REQUIRE argument list with parentheses
        self.expect(Token::LParen)?;
        let mut args = Vec::new();
        if self.lookahead != Token::RParen {
            loop {
                args.push(self.parse_expression()?);
                if self.lookahead == Token::Comma {
                    self.advance()?;
                    continue;
                }
                break;
            }
        }
        self.expect(Token::RParen)?;

        self.expect(Token::Semicolon)?;
        Ok(Statement::Call(qualified_name, args))
    }

    fn parse_qualified_name(&mut self) -> LppoResult<QualifiedName> {
        let mut path = Vec::new();
        let mut name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
            self.advance()?;
            n
        } else {
            return Err(LppoError::unexpected_token_at(
                "identifier",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            ));
        };

        // Parse qualified path separators
        while self.lookahead == Token::DoubleColon {
            self.advance()?;
            path.push(name);
            name = if let Some(n) = self.token_as_identifier(&self.lookahead.clone()) {
                self.advance()?;
                n
            } else {
                return Err(LppoError::unexpected_token_at(
                    "identifier after ::",
                    &format!("{:?}", self.lookahead),
                    self.position.clone(),
                ));
            };
        }

        Ok(QualifiedName { path, name })
    }

    fn parse_parallel(&mut self) -> LppoResult<Statement> {
        self.expect(Token::Parallel)?;
        self.expect(Token::LBrace)?;
        let mut branches = Vec::new();
        while self.lookahead != Token::RBrace {
            match self.lookahead.clone() {
                Token::Out => {
                    if let Statement::Emit(exprs) = self.parse_emit()? {
                        // each expression becomes its own parallel branch
                        for e in exprs {
                            branches.push(e);
                        }
                    }
                }
                Token::Parallel => {
                    return Err(LppoError::unexpected_token_at(
                        "out statement inside parallel block",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                }
                Token::RBrace => break,
                _ => {
                    return Err(LppoError::unexpected_token_at(
                        "out statement inside parallel block",
                        &format!("{:?}", self.lookahead),
                        self.position.clone(),
                    ));
                }
            }
        }
        self.expect(Token::RBrace)?;
        Ok(Statement::Parallel(branches))
    }

    fn expect(&mut self, expected: Token) -> LppoResult<()> {
        if self.lookahead == expected {
            self.advance()?;
            Ok(())
        } else if expected == Token::Greater && self.lookahead == Token::RShift {
            // Split `>>` into `>` `>` for nested generic type closings like `Arr<Int64>>`
            self.pending = Some(Token::Greater);
            self.advance()?;
            Ok(())
        } else {
            let expected_str = match expected {
                Token::Proc => "keyword 'proc'".to_string(),
                Token::Parallel => "keyword 'parallel'".to_string(),
                Token::Out => "keyword 'out'".to_string(),
                Token::Call => "keyword 'call'".to_string(),
                Token::Identifier(_) => "identifier".to_string(),
                Token::StringLiteral(_) => "string literal".to_string(),
                Token::LBrace => "'{'".to_string(),
                Token::RBrace => "'}'".to_string(),
                Token::Semicolon => "';'".to_string(),
                Token::Eof => "end of file".to_string(),
                _ => "token".to_string(),
            };
            let found_str = format!("{:?}", self.lookahead);
            Err(LppoError::unexpected_token_at(
                &expected_str,
                &found_str,
                self.position.clone(),
            ))
        }
    }

    fn advance(&mut self) -> LppoResult<()> {
        if let Some(tok) = self.pending.take() {
            self.lookahead = tok;
        } else {
            self.lookahead = self.lexer.next_token()?;
        }
        self.position = self.lexer.position();
        Ok(())
    }

    /// Expect a `Token::Number` literal and return its value as a usize lane count.
    fn expect_lanes(&mut self) -> LppoResult<usize> {
        match &self.lookahead {
            Token::Number(n) => {
                let n = *n;
                self.advance()?;
                if n < 1 {
                    return Err(LppoError::unexpected_token_at(
                        "vector lane count (must be >= 1)",
                        &format!("{n}"),
                        self.position.clone(),
                    ));
                }
                Ok(n as usize)
            }
            _ => Err(LppoError::unexpected_token_at(
                "integer lane count",
                &format!("{:?}", self.lookahead),
                self.position.clone(),
            )),
        }
    }

    /// Extract an identifier name from tokens that can act as identifiers (including type tokens)
    fn token_as_identifier(&self, tok: &Token) -> Option<String> {
        match tok {
            Token::Identifier(name) => Some(name.clone()),
            // Type tokens that can be used as identifiers in use paths
            Token::TypeVec => Some("Vec".to_string()),
            Token::TypeHashMap => Some("HashMap".to_string()),
            Token::TypeHashSet => Some("HashSet".to_string()),
            Token::TypeLinkedList => Some("LinkedList".to_string()),
            Token::TypeBTreeMap => Some("BTreeMap".to_string()),
            Token::TypeBTreeSet => Some("BTreeSet".to_string()),
            Token::TypeBox => Some("Box".to_string()),
            Token::TypeRc => Some("Rc".to_string()),
            Token::TypeArc => Some("Arc".to_string()),
            Token::TypeU8 => Some("U8".to_string()),
            Token::TypeU16 => Some("U16".to_string()),
            Token::TypeU32 => Some("U32".to_string()),
            Token::TypeU64 => Some("U64".to_string()),
            Token::TypeU128 => Some("U128".to_string()),
            Token::TypeI8 => Some("I8".to_string()),
            Token::TypeI16 => Some("I16".to_string()),
            Token::TypeI32 => Some("I32".to_string()),
            Token::TypeI128 => Some("I128".to_string()),
            Token::TypeF32 => Some("F32".to_string()),
            Token::TypeF64 => Some("F64".to_string()),
            Token::TypeOption => Some("Option".to_string()),
            Token::TypeResult => Some("Result".to_string()),
            Token::TypeString => Some("String".to_string()),
            Token::TypePath => Some("Path".to_string()),
            Token::TypePathBuf => Some("PathBuf".to_string()),
            Token::TypeBytes => Some("Bytes".to_string()),
            Token::TypeByteString => Some("ByteString".to_string()),
            Token::TypeRawStr => Some("RawStr".to_string()),
            Token::TypeInterpolated => Some("InterpolatedString".to_string()),
            Token::TypeFile => Some("File".to_string()),
            Token::TypeBufReader => Some("BufReader".to_string()),
            Token::TypeBufWriter => Some("BufWriter".to_string()),
            Token::TypeTcpStream => Some("TcpStream".to_string()),
            Token::TypeUdpSocket => Some("UdpSocket".to_string()),
            Token::TypeMutex => Some("Mutex".to_string()),
            Token::TypeDuration => Some("Duration".to_string()),
            Token::TypeInstant => Some("Instant".to_string()),
            Token::TypeDateTime => Some("DateTime".to_string()),
            Token::TypeFuture => Some("Future".to_string()),
            Token::TypeTask => Some("Task".to_string()),
            Token::TypeAtomic => Some("Atomic".to_string()),
            Token::Async => Some("async".to_string()),
            Token::Await => Some("await".to_string()),
            Token::SelfType => Some("Self".to_string()),
            Token::SelfValue => Some("self".to_string()),
            // Enum variant tokens for pattern matching
            Token::Some => Some("Some".to_string()),
            Token::None => Some("None".to_string()),
            Token::Ok => Some("Ok".to_string()),
            Token::Err => Some("Err".to_string()),
            // Common tokens that are over-reserved but should work as identifiers
            Token::Json => Some("json".to_string()),
            Token::Csv => Some("csv".to_string()),
            Token::Xml => Some("xml".to_string()),
            Token::Yaml => Some("yaml".to_string()),
            Token::Toml => Some("toml".to_string()),
            Token::Base => Some("base".to_string()),
            Token::Test => Some("test".to_string()),
            Token::Info => Some("info".to_string()),
            Token::Warning => Some("warning".to_string()),
            Token::Error => Some("error".to_string()),
            Token::Log => Some("log".to_string()),
            Token::Hash => Some("hash".to_string()),
            Token::Random => Some("random".to_string()),
            Token::Binary => Some("binary".to_string()),
            Token::Hex => Some("hex".to_string()),
            Token::Base64 => Some("base64".to_string()),
            Token::Final => Some("final".to_string()),
            Token::Virtual => Some("virtual".to_string()),
            Token::Abstract => Some("abstract".to_string()),
            Token::Partial => Some("partial".to_string()),
            Token::Sealed => Some("sealed".to_string()),
            Token::Property => Some("property".to_string()),
            Token::Extension => Some("extension".to_string()),
            Token::Constraint => Some("constraint".to_string()),
            Token::Where => Some("where".to_string()),
            Token::Simd => Some("simd".to_string()),
            Token::Splat => Some("splat".to_string()),
            Token::Gpu => Some("gpu".to_string()),
            Token::Jit => Some("jit".to_string()),
            Token::Kernel => Some("kernel".to_string()),
            Token::Grid => Some("grid".to_string()),
            Token::Block => Some("block".to_string()),
            Token::Device => Some("device".to_string()),
            Token::Thread => Some("thread".to_string()),
            Token::AssertEq => Some("assert_eq".to_string()),
            Token::AssertNe => Some("assert_ne".to_string()),
            Token::Assert => Some("assert".to_string()),
            Token::Panic => Some("panic".to_string()),
            Token::Debug => Some("debug".to_string()),
            Token::Print => Some("print".to_string()),
            Token::Println => Some("println".to_string()),
            Token::Env => Some("env".to_string()),
            Token::File => Some("file".to_string()),
            Token::Alloc => Some("alloc".to_string()),
            Token::Range => Some("range".to_string()),
            Token::Reduce => Some("reduce".to_string()),
            Token::Phantom => Some("phantom".to_string()),
            Token::New => Some("new".to_string()),
            // Allow most soft keywords to be used as identifiers
            _ => None,
        }
    }
}

#[cfg(test)]
mod strict_type_tests {
    use super::*;

    #[test]
    fn test_missing_type_annotation_let() {
        let source = "pub proc main() -> Void { let own x = 42; }";
        let result = parse_program(source);
        assert!(result.is_err());
        match result {
            Err(LppoError::SyntaxError { message, .. }) => {
                assert!(message.contains("missing type annotation for variable 'x'"));
            }
            _ => panic!("Expected SyntaxError for missing type annotation"),
        }
    }

    #[test]
    fn test_missing_type_annotation_for_loop() {
        let source = "pub proc main() -> Void { for i in [1,2,3] { out i; } }";
        let result = parse_program(source);
        assert!(result.is_err());
        match result {
            Err(LppoError::SyntaxError { message, .. }) => {
                assert!(message.contains("missing type annotation for loop variable 'i'"));
            }
            _ => panic!("Expected SyntaxError for missing type annotation in for loop"),
        }
    }

    #[test]
    fn test_missing_type_annotation_parameter() {
        let source = "pub proc test(x) -> Void { out x; }";
        let result = parse_program(source);
        assert!(result.is_err());
        match result {
            Err(LppoError::SyntaxError { message, .. }) => {
                assert!(message.contains("missing type annotation for parameter 'x'"));
            }
            _ => panic!("Expected SyntaxError for missing parameter type"),
        }
    }

    #[test]
    fn test_valid_type_annotations() {
        let source = r#"
            pub proc main() -> Void {
                let own x: Int64 = 42;
                for i: Int64 in [1, 2, 3] {
                    out i;
                }
            }
        "#;
        let result = parse_program(source);
        assert!(
            result.is_ok(),
            "Valid code with type annotations should parse successfully"
        );
    }

    #[test]
    fn test_procedure_with_typed_parameters() {
        let source = r#"
            pub proc add(a: Int64, b: Int64) -> Int64 {
                let own result: Int64 = a + b;
                return result;
            }
        "#;
        let result = parse_program(source);
        assert!(
            result.is_ok(),
            "Procedure with typed parameters should parse successfully"
        );
    }

    #[test]
    fn test_struct_init_expression() {
        // Struct init is parsed in parse_let context: let p: Player = Player { hp: 100, mp: 50 };
        let mut parser = Parser::new("let p: Player = Player { hp: 100, mp: 50 };").unwrap();
        let stmt = parser.parse_statement().unwrap();
        match stmt {
            Statement::Let {
                name, typ, expr, ..
            } => {
                assert_eq!(name, "p");
                match expr {
                    Expr::StructInit { name, fields } => {
                        assert_eq!(name, "Player");
                        assert_eq!(fields.len(), 2);
                        assert_eq!(fields[0].0, "hp");
                        assert!(matches!(fields[0].1, Expr::Int(100)));
                        assert_eq!(fields[1].0, "mp");
                        assert!(matches!(fields[1].1, Expr::Int(50)));
                        assert_eq!(parser.lookahead, Token::Eof);
                    }
                    other => panic!("Expected StructInit, got {:?}", other),
                }
            }
            other => panic!("Expected Let, got {:?}", other),
        }
    }

    #[test]
    fn test_struct_init_expression_trailing_comma() {
        let mut parser = Parser::new("let p: Point = Point { x: 1, y: 2, };").unwrap();
        let stmt = parser.parse_statement().unwrap();
        match stmt {
            Statement::Let { expr, .. } => match expr {
                Expr::StructInit { name, fields } => {
                    assert_eq!(name, "Point");
                    assert_eq!(fields.len(), 2);
                }
                other => panic!("Expected StructInit, got {:?}", other),
            },
            other => panic!("Expected Let, got {:?}", other),
        }
    }
}
