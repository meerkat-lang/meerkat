use super::*;
use crate::runtime::html::HtmlTemplateBuilder;
use crate::runtime::interner::Interner;
use crate::runtime::limits::{MAX_SCOPE_DEPTH, MAX_TYPE_DEPTH};
use crate::runtime::tt::Param;

/// Verify that type checking empty program passes
#[test]
fn test_empty_program() {
    let mut classes = Env::new(None);
    let res = check(&[], &mut classes);
    assert!(res.is_ok())
}

/// Verify that type depth verification works as expected
#[test]
fn test_type_depth_calculation() {
    assert!(check_type(&Type::Int, 1).is_ok());
    let func = Type::Func(
        Box::new(Type::Int),
        Box::new(Type::Func(Box::new(Type::Bool), Box::new(Type::String))),
    );
    assert!(check_type(&func, 1).is_ok());
}

/// Verify that type annotations at the exact depth limit
/// are accepted, while those exceeding the limit
/// `MAX_TYPE_DEPTH` are rejected
#[test]
fn test_deep_annotation_rejected() {
    let mut interner = Interner::new();
    let name_s = interner.insert("my_service");
    let var_x = interner.insert("x");

    // Exact limit succeeds: depth == `MAX_TYPE_DEPTH`
    let mut ok_ty = Type::Int;
    for _ in 0..(MAX_TYPE_DEPTH - 1) {
        ok_ty = Type::List(Box::new(ok_ty));
    }
    let decls_ok = vec![Decl::VarDecl {
        name: var_x,
        ty: Some(ok_ty),
        val: Expr::List(vec![]),
    }];
    let program_ok = vec![Stmt::Service {
        name: name_s,
        decls: decls_ok,
    }];
    let mut classes = Env::new(None);
    assert!(check(&program_ok, &mut classes).is_ok());

    // Exceeding limit fails: depth == `MAX_TYPE_DEPTH` + `1`
    let mut fail_ty = Type::Int;
    for _ in 0..MAX_TYPE_DEPTH {
        fail_ty = Type::List(Box::new(fail_ty));
    }
    let decls_fail = vec![Decl::VarDecl {
        name: var_x,
        ty: Some(fail_ty),
        val: Expr::List(vec![]),
    }];
    let program_fail = vec![Stmt::Service {
        name: name_s,
        decls: decls_fail,
    }];
    let mut classes = Env::new(None);
    let res = check(&program_fail, &mut classes);
    assert_eq!(res, Err(Error::DepthLimitExceeded));
}

/// Verify basic primitive assignments
#[test]
fn test_primitive_checking() {
    let mut interner = Interner::new();
    let name_s = interner.insert("my_service");
    let var_x = interner.insert("x");
    let decls = vec![Decl::VarDecl {
        name: var_x,
        ty: Some(Type::Int),
        val: Expr::Literal {
            val: Value::Int { val: 42 },
        },
    }];
    let program = vec![Stmt::Service {
        name: name_s,
        decls,
    }];
    let mut classes = Env::new(None);
    let res = check(&program, &mut classes);
    assert!(res.is_ok());
    let st = classes.find(name_s).unwrap();
    assert_eq!(st.fields().find(var_x), Some(&Type::Int))
}

/// Verify type mismatches are rejected
#[test]
fn test_primitive_mismatch() {
    let mut interner = Interner::new();
    let name_s = interner.insert("my_service");
    let var_x = interner.insert("x");
    let decls = vec![Decl::VarDecl {
        name: var_x,
        ty: Some(Type::Int),
        val: Expr::Literal {
            val: Value::String {
                val: "bad".to_string(),
            },
        },
    }];
    let program = vec![Stmt::Service {
        name: name_s,
        decls,
    }];
    let mut classes = Env::new(None);
    let res = check(&program, &mut classes);
    assert_eq!(
        res,
        Err(Error::TypeMismatch {
            expected: Box::new(Type::Int),
            found: Box::new(Type::String),
        })
    )
}

/// Verify annotated function type checking and calls
#[test]
fn test_function_calls() {
    let mut interner = Interner::new();
    let name_s = interner.insert("my_service");
    let var_f = interner.insert("f");
    let var_x = interner.insert("x");
    let decls = vec![
        Decl::VarDecl {
            name: var_f,
            ty: Some(Type::Func(Box::new(Type::Int), Box::new(Type::Int))),
            val: Expr::Func {
                params: vec![Param {
                    name: interner.insert("a"),
                    ty: Some(Type::Int),
                }],
                body: Box::new(Expr::Variable {
                    name: interner.insert("a"),
                }),
                return_ty: Some(Type::Int),
            },
        },
        Decl::VarDecl {
            name: var_x,
            ty: Some(Type::Int),
            val: Expr::Call {
                func: Box::new(Expr::Variable { name: var_f }),
                args: vec![Expr::Literal {
                    val: Value::Int { val: 10 },
                }],
            },
        },
    ];
    let program = vec![Stmt::Service {
        name: name_s,
        decls,
    }];
    let mut classes = Env::new(None);
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify Error formatting produces expected messages
#[test]
fn test_error_display() {
    assert_eq!(
        Error::DepthLimitExceeded.to_string(),
        "depth limit exceeded."
    );
    assert_eq!(Error::CannotInferType.to_string(), "cannot infer type.");
    assert_eq!(Error::InvalidTupleArity.to_string(), "invalid tuple arity.");
    assert_eq!(Error::NotAFunction.to_string(), "not a function.");
}

/// Verify deeply nested type structures fail depth checking
#[test]
fn test_scope_depth_limit() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let name_x = interner.insert("x");
    let mut ty = Type::Int;
    for _ in 0..=MAX_TYPE_DEPTH {
        ty = Type::List(Box::new(ty));
    }
    let decls = vec![Decl::VarDecl {
        name: name_x,
        ty: Some(ty),
        val: Expr::Literal {
            val: Value::Int { val: 42 },
        },
    }];
    let program = vec![Stmt::Service {
        name: name_s,
        decls,
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::DepthLimitExceeded))
}

/// Verify deeply nested expressions trigger DepthLimitExceeded
#[test]
fn test_expression_depth_limit() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let name_x = interner.insert("x");
    let mut expr = Expr::Literal {
        val: Value::Int { val: 1 },
    };
    for _ in 0..=MAX_SCOPE_DEPTH {
        expr = Expr::Unop {
            op: UnOp::Neg,
            expr: Box::new(expr),
        };
    }
    let decls = vec![Decl::VarDecl {
        name: name_x,
        ty: Some(Type::Int),
        val: expr,
    }];
    let program = vec![Stmt::Service {
        name: name_s,
        decls,
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::DepthLimitExceeded))
}

/// Verify checking of action statements
#[test]
fn test_action_statements() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![
        Stmt::Service {
            name: name_s,
            decls: vec![Decl::VarDecl {
                name: interner.insert("v"),
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            }],
        },
        Stmt::Test {
            service_name: name_s,
            stmts: vec![
                ActionStmt::Let {
                    name: interner.insert("x"),
                    ty: None,
                    expr: Expr::Literal {
                        val: Value::Bool { val: true },
                    },
                },
                ActionStmt::Assert(
                    Expr::Variable {
                        name: interner.insert("x"),
                    },
                    "x".to_string(),
                ),
                ActionStmt::Assign {
                    name: interner.insert("v"),
                    expr: Expr::Literal {
                        val: Value::Int { val: 10 },
                    },
                },
                ActionStmt::For {
                    var: interner.insert("i"),
                    iterable: Expr::Range {
                        start: Box::new(Expr::Literal {
                            val: Value::Int { val: 0 },
                        }),
                        end: Box::new(Expr::Literal {
                            val: Value::Int { val: 5 },
                        }),
                    },
                    body: vec![ActionStmt::Expr(Expr::Variable {
                        name: interner.insert("i"),
                    })],
                },
            ],
        },
    ];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify that invalid assign to unbound variable is rejected
#[test]
fn test_action_assign_unbound() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![
        Stmt::Service {
            name: name_s,
            decls: vec![],
        },
        Stmt::Test {
            service_name: name_s,
            stmts: vec![ActionStmt::Assign {
                name: interner.insert("unbound"),
                expr: Expr::Literal {
                    val: Value::Int { val: 1 },
                },
            }],
        },
    ];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::UnboundVariable(interner.insert("unbound"))))
}

/// Verify for loop rejects non-iterable values
#[test]
fn test_for_loop_non_iterable() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![
        Stmt::Service {
            name: name_s,
            decls: vec![],
        },
        Stmt::Test {
            service_name: name_s,
            stmts: vec![ActionStmt::For {
                var: interner.insert("i"),
                iterable: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
                body: vec![],
            }],
        },
    ];
    let res = check(&program, &mut classes);
    assert!(res.is_err())
}

/// Verify unary and binary operations checking
#[test]
fn test_operator_checking() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::VarDecl {
                name: interner.insert("v1"),
                ty: Some(Type::Bool),
                val: Expr::Unop {
                    op: UnOp::Not,
                    expr: Box::new(Expr::Literal {
                        val: Value::Bool { val: false },
                    }),
                },
            },
            Decl::VarDecl {
                name: interner.insert("v2"),
                ty: Some(Type::Int),
                val: Expr::Binop {
                    op: BinOp::Sub,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Int { val: 10 },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 5 },
                    }),
                },
            },
            Decl::VarDecl {
                name: interner.insert("v3"),
                ty: Some(Type::Bool),
                val: Expr::Binop {
                    op: BinOp::Eq,
                    expr1: Box::new(Expr::Literal {
                        val: Value::Int { val: 5 },
                    }),
                    expr2: Box::new(Expr::Literal {
                        val: Value::Int { val: 5 },
                    }),
                },
            },
        ],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify type checking of conditional expressions
#[test]
fn test_if_expression() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("v"),
            ty: Some(Type::Int),
            val: Expr::If {
                cond: Box::new(Expr::Literal {
                    val: Value::Bool { val: true },
                }),
                expr1: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
                expr2: Box::new(Expr::Literal {
                    val: Value::Int { val: 2 },
                }),
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify list checking and empty list failures
#[test]
fn test_list_checking() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("xs"),
            ty: None,
            val: Expr::List(vec![]),
        }],
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::CannotInferType));

    let program2 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("xs"),
            ty: Some(Type::List(Box::new(Type::Int))),
            val: Expr::List(vec![]),
        }],
    }];
    let mut classes2 = Env::new(None);
    assert!(check(&program2, &mut classes2).is_ok());
}

/// Verify tuple arity mismatch is rejected
#[test]
fn test_tuple_arity_mismatch() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("t"),
            ty: Some(Type::Tuple(
                TupleType::new(vec![Type::Int, Type::Int]).unwrap(),
            )),
            val: Expr::Tuple {
                val: vec![Expr::Literal {
                    val: Value::Int { val: 1 },
                }],
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::InvalidTupleArity))
}

/// Verify member dependencies that are cyclic fail inference
#[test]
fn test_circular_dependency() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let name_a = interner.insert("a");
    let name_b = interner.insert("b");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::VarDecl {
                name: name_a,
                ty: None,
                val: Expr::Variable { name: name_b },
            },
            Decl::VarDecl {
                name: name_b,
                ty: None,
                val: Expr::Variable { name: name_a },
            },
        ],
    }];
    let res = check(&program, &mut classes);
    assert_eq!(
        res,
        Err(Error::RecursiveTypeInference {
            service: name_s,
            member: name_a
        })
    )
}

/// A recursive member without an annotation is rejected with a hint to add
/// one, not as a dependency cycle: the repeated reference is inside a lambda
/// body, so it is read only when the function is called (#418). Annotating
/// the member (either one, for mutual recursion) makes it check.
#[test]
fn test_recursive_member_suggests_annotation() {
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let name_g = interner.insert("g");
    let name_even = interner.insert("even");
    let name_odd = interner.insert("odd");
    let name_n = interner.insert("n");
    let int_to_int = || Type::Func(Box::new(Type::Int), Box::new(Type::Int));
    // fn (n: int) => callee(n)
    let calls = |callee: Symbol| Expr::Func {
        params: vec![Param {
            name: name_n,
            ty: Some(Type::Int),
        }],
        body: Box::new(Expr::Call {
            func: Box::new(Expr::Variable { name: callee }),
            args: vec![Expr::Variable { name: name_n }],
        }),
        return_ty: None,
    };
    let def = |name: Symbol, ty: Option<Type>, val: Expr| Decl::DefDecl {
        name,
        ty,
        val,
        is_pub: false,
    };
    let program = |decls: Vec<Decl>| {
        vec![Stmt::Service {
            name: name_s,
            decls,
        }]
    };

    // Self-recursion, unannotated: the annotation hint, naming g.
    let mut classes = Env::new(None);
    assert_eq!(
        check(
            &program(vec![def(name_g, None, calls(name_g))]),
            &mut classes
        ),
        Err(Error::RecursiveMemberNeedsAnnotation {
            service: name_s,
            member: name_g
        })
    );

    // Self-recursion, annotated: checks.
    let mut classes = Env::new(None);
    assert!(check(
        &program(vec![def(name_g, Some(int_to_int()), calls(name_g))]),
        &mut classes
    )
    .is_ok());

    // Mutual recursion, neither annotated: the hint, naming the first member.
    let mut classes = Env::new(None);
    assert_eq!(
        check(
            &program(vec![
                def(name_even, None, calls(name_odd)),
                def(name_odd, None, calls(name_even)),
            ]),
            &mut classes
        ),
        Err(Error::RecursiveMemberNeedsAnnotation {
            service: name_s,
            member: name_even
        })
    );

    // Mutual recursion, one annotated: checks.
    let mut classes = Env::new(None);
    assert!(check(
        &program(vec![
            def(name_even, Some(int_to_int()), calls(name_odd)),
            def(name_odd, None, calls(name_even)),
        ]),
        &mut classes
    )
    .is_ok());
}

/// Verify member access across different services
#[test]
fn test_cross_service_member_access() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let s1 = interner.insert("s1");
    let s2 = interner.insert("s2");
    let val_x = interner.insert("x");
    let program = vec![
        Stmt::Service {
            name: s1,
            decls: vec![Decl::VarDecl {
                name: val_x,
                ty: Some(Type::Int),
                val: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
            }],
        },
        Stmt::Service {
            name: s2,
            decls: vec![Decl::VarDecl {
                name: interner.insert("y"),
                ty: Some(Type::Int),
                val: Expr::MemberAccess {
                    service_name: s1,
                    member_name: val_x,
                },
            }],
        },
    ];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify html expressions are typed as string
#[test]
fn test_html_expression() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let mut builder = HtmlTemplateBuilder::new();
    builder.push_text("hello");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("h"),
            ty: Some(Type::String),
            val: Expr::Html(builder.build()),
        }],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify table placeholders type check
#[test]
fn test_placeholder_expressions() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("tab"),
            ty: Some(Type::Unit),
            val: Expr::Table {
                schema: vec![],
                records: vec![],
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// A `map` has the type of its body, and a `fold` must match the accumulator.
#[test]
fn test_map_and_fold_use_row_types() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let tasks = interner.insert("tasks");
    let minutes = interner.insert("minutes");
    let id = interner.insert("id");
    let m = interner.insert("m");
    let acc = interner.insert("acc");
    let item = interner.insert("item");
    let open = interner.insert("open");

    let add = Expr::Binop {
        op: BinOp::Add,
        expr1: Box::new(Expr::Variable { name: acc }),
        expr2: Box::new(Expr::Variable { name: item }),
    };
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::TableDecl {
                name: tasks,
                fields: vec![
                    Field {
                        name: id,
                        ty: TableType::Int,
                    },
                    Field {
                        name: minutes,
                        ty: TableType::Int,
                    },
                ],
            },
            Decl::DefDecl {
                name: open,
                ty: None,
                is_pub: false,
                val: Expr::Map {
                    var: m,
                    table_name: tasks,
                    where_clause: Box::new(Expr::Binop {
                        op: BinOp::Gt,
                        expr1: Box::new(Expr::MemberAccess {
                            service_name: m,
                            member_name: minutes,
                        }),
                        expr2: Box::new(Expr::Literal {
                            val: Value::Int { val: 0 },
                        }),
                    }),
                    body: Box::new(Expr::MemberAccess {
                        service_name: m,
                        member_name: id,
                    }),
                },
            },
            Decl::DefDecl {
                name: interner.insert("total"),
                ty: None,
                is_pub: false,
                val: Expr::Fold {
                    table_name: tasks,
                    column_name: minutes,
                    operation: Box::new(Expr::Func {
                        params: vec![
                            Param {
                                name: acc,
                                ty: Some(Type::Int),
                            },
                            Param {
                                name: item,
                                ty: Some(Type::Int),
                            },
                        ],
                        body: Box::new(add),
                        return_ty: None,
                    }),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
            },
        ],
    }];
    assert!(check(&program, &mut classes).is_ok());
    let open_ty = classes
        .find(name_s)
        .unwrap()
        .fields()
        .find(open)
        .unwrap()
        .clone();
    assert_eq!(open_ty, Type::List(Box::new(Type::Int)));

    let bad_where = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::TableDecl {
                name: tasks,
                fields: vec![Field {
                    name: minutes,
                    ty: TableType::Int,
                }],
            },
            Decl::DefDecl {
                name: open,
                ty: None,
                is_pub: false,
                val: Expr::Map {
                    var: m,
                    table_name: tasks,
                    where_clause: Box::new(Expr::MemberAccess {
                        service_name: m,
                        member_name: minutes,
                    }),
                    body: Box::new(Expr::MemberAccess {
                        service_name: m,
                        member_name: minutes,
                    }),
                },
            },
        ],
    }];
    let mut classes = Env::new(None);
    assert!(matches!(
        check(&bad_where, &mut classes),
        Err(Error::TypeMismatch { .. })
    ));

    let bad_fold = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::TableDecl {
                name: tasks,
                fields: vec![Field {
                    name: minutes,
                    ty: TableType::Int,
                }],
            },
            Decl::DefDecl {
                name: interner.insert("total"),
                ty: None,
                is_pub: false,
                val: Expr::Fold {
                    table_name: tasks,
                    column_name: minutes,
                    operation: Box::new(Expr::Func {
                        params: vec![
                            Param {
                                name: acc,
                                ty: Some(Type::String),
                            },
                            Param {
                                name: item,
                                ty: Some(Type::Int),
                            },
                        ],
                        body: Box::new(Expr::Variable { name: acc }),
                        return_ty: None,
                    }),
                    identity: Box::new(Expr::Literal {
                        val: Value::Int { val: 0 },
                    }),
                },
            },
        ],
    }];
    let mut classes = Env::new(None);
    assert!(matches!(
        check(&bad_fold, &mut classes),
        Err(Error::TypeMismatch { .. })
    ));
}

/// Verify that invalid function parameters trigger errors
#[test]
fn test_function_parameter_mismatches() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let p1 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("f"),
            ty: Some(Type::Func(Box::new(Type::Int), Box::new(Type::Int))),
            val: Expr::Func {
                params: vec![],
                body: Box::new(Expr::Literal {
                    val: Value::Int { val: 42 },
                }),
                return_ty: None,
            },
        }],
    }];
    assert!(check(&p1, &mut classes).is_err());

    let p2 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("f"),
            ty: Some(Type::Func(Box::new(Type::Int), Box::new(Type::Int))),
            val: Expr::Func {
                params: vec![
                    Param {
                        name: interner.insert("a"),
                        ty: None,
                    },
                    Param {
                        name: interner.insert("b"),
                        ty: None,
                    },
                ],
                body: Box::new(Expr::Literal {
                    val: Value::Int { val: 42 },
                }),
                return_ty: None,
            },
        }],
    }];
    let mut classes2 = Env::new(None);
    assert!(check(&p2, &mut classes2).is_err());
}

/// Verify function call arguments and function types are validated
#[test]
fn test_call_mismatches() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let p1 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("x"),
            ty: None,
            val: Expr::Call {
                func: Box::new(Expr::Literal {
                    val: Value::Int { val: 42 },
                }),
                args: vec![],
            },
        }],
    }];
    assert_eq!(check(&p1, &mut classes), Err(Error::NotAFunction));

    let p2 = vec![Stmt::Service {
        name: name_s,
        decls: vec![
            Decl::VarDecl {
                name: interner.insert("f"),
                ty: Some(Type::Func(Box::new(Type::Unit), Box::new(Type::Int))),
                val: Expr::Func {
                    params: vec![],
                    body: Box::new(Expr::Literal {
                        val: Value::Int { val: 42 },
                    }),
                    return_ty: None,
                },
            },
            Decl::VarDecl {
                name: interner.insert("x"),
                ty: None,
                val: Expr::Call {
                    func: Box::new(Expr::Variable {
                        name: interner.insert("f"),
                    }),
                    args: vec![Expr::Literal {
                        val: Value::Int { val: 1 },
                    }],
                },
            },
        ],
    }];
    assert!(check(&p2, &mut classes).is_err());
}

/// Verify that mixed lists yield a type mismatch error
#[test]
fn test_mixed_list_values() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("xs"),
            ty: None,
            val: Expr::Literal {
                val: Value::List {
                    vals: vec![
                        Value::Int { val: 1 },
                        Value::String {
                            val: "bad".to_string(),
                        },
                    ],
                },
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_err())
}

/// Verify keyval expression type inference
#[test]
fn test_keyval_expression() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("kv"),
            ty: Some(Type::Int),
            val: Expr::KeyVal {
                name: interner.insert("k"),
                value: Box::new(Expr::Literal {
                    val: Value::Int { val: 1 },
                }),
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify tuple with single element is rejected during inference
#[test]
fn test_tuple_single_element_inference() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("t"),
            ty: None,
            val: Expr::Tuple {
                val: vec![Expr::Literal {
                    val: Value::Int { val: 1 },
                }],
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::InvalidTupleArity))
}

/// Verify tuple with single element is checked against Type::Unit
/// and rejected
#[test]
fn test_tuple_single_element_checking() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let program = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("t"),
            ty: Some(Type::Unit),
            val: Expr::Tuple {
                val: vec![Expr::Literal {
                    val: Value::Int { val: 1 },
                }],
            },
        }],
    }];
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::InvalidTupleArity))
}

/// Verify that contradictory return and parameter type annotations on
/// lambdas in checking mode are rejected
#[test]
fn test_lambda_annotations_in_checking_mode() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    // Test contradictory return type: expected int -> int,
    // annotated int -> string
    let program1 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("f"),
            ty: Some(Type::Func(Box::new(Type::Int), Box::new(Type::Int))),
            val: Expr::Func {
                params: vec![Param {
                    name: interner.insert("x"),
                    ty: Some(Type::Int),
                }],
                body: Box::new(Expr::Literal {
                    val: Value::Int { val: 5 },
                }),
                return_ty: Some(Type::String),
            },
        }],
    }];
    let res1 = check(&program1, &mut classes);
    assert_eq!(
        res1,
        Err(Error::TypeMismatch {
            expected: Box::new(Type::Int),
            found: Box::new(Type::String),
        })
    );
    // Test contradictory parameter type: expected int -> int,
    // annotated string -> int
    let program2 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("g"),
            ty: Some(Type::Func(Box::new(Type::Int), Box::new(Type::Int))),
            val: Expr::Func {
                params: vec![Param {
                    name: interner.insert("x"),
                    ty: Some(Type::String),
                }],
                body: Box::new(Expr::Literal {
                    val: Value::Int { val: 5 },
                }),
                return_ty: Some(Type::Int),
            },
        }],
    }];
    let res2 = check(&program2, &mut classes);
    assert_eq!(
        res2,
        Err(Error::TypeMismatch {
            expected: Box::new(Type::Int),
            found: Box::new(Type::String),
        })
    );
    // Test contradictory tuple parameter type: expected
    // (int, int) -> int, annotated (string, int) -> int
    let program3 = vec![Stmt::Service {
        name: name_s,
        decls: vec![Decl::VarDecl {
            name: interner.insert("h"),
            ty: Some(Type::Func(
                Box::new(Type::Tuple(
                    TupleType::new(vec![Type::Int, Type::Int]).unwrap(),
                )),
                Box::new(Type::Int),
            )),
            val: Expr::Func {
                params: vec![
                    Param {
                        name: interner.insert("x"),
                        ty: Some(Type::String),
                    },
                    Param {
                        name: interner.insert("y"),
                        ty: Some(Type::Int),
                    },
                ],
                body: Box::new(Expr::Literal {
                    val: Value::Int { val: 5 },
                }),
                return_ty: Some(Type::Int),
            },
        }],
    }];
    let res3 = check(&program3, &mut classes);
    assert_eq!(
        res3,
        Err(Error::TypeMismatch {
            expected: Box::new(Type::Int),
            found: Box::new(Type::String),
        })
    );
}

/// Verify that a local service referencing a member of an imported service
/// is fully type-checked when the unified AST contains the imported service's
/// declarations (as produced by on_node_startup before static_checks).
#[test]
fn test_import_member_access_resolves_with_unified_ast() {
    let mut interner = Interner::new();
    let remote_svc = interner.insert("na");
    let local_svc = interner.insert("nb");
    let remote_member = interner.insert("get_x");
    let local_val = interner.insert("val");

    // Program simulating unified_ast:
    //   import na           <- marks na as imported
    //   service na { pub def get_x = 42; }   <- from fetched source
    //   service nb { pub def val = na.get_x; }
    let program = vec![
        Stmt::Import {
            path: "na".to_string(),
            service_name: remote_svc,
        },
        Stmt::Service {
            name: remote_svc,
            decls: vec![Decl::DefDecl {
                name: remote_member,
                ty: None,
                is_pub: true,
                val: Expr::Literal {
                    val: Value::Int { val: 42 },
                },
            }],
        },
        Stmt::Service {
            name: local_svc,
            decls: vec![Decl::DefDecl {
                name: local_val,
                ty: None,
                is_pub: false,
                val: Expr::MemberAccess {
                    service_name: remote_svc,
                    member_name: remote_member,
                },
            }],
        },
    ];
    let mut classes = Env::new(None);
    let res = check(&program, &mut classes);
    assert!(res.is_ok())
}

/// Verify that a `MemberAccess` expression targeting a service that is
/// neither declared locally nor imported still produces a hard error.
/// This is the negative/defensive case ensuring the import bypass is
/// precisely scoped to services registered via `Stmt::Import`
#[test]
fn test_unknown_service_member_access_errors() {
    let mut interner = Interner::new();
    let ghost_svc = interner.insert("ghost");
    let local_svc = interner.insert("nb");
    let ghost_member = interner.insert("val");
    let local_def = interner.insert("x");

    // Program: `service nb { pub def x = ghost.val; }` — `ghost` is not imported
    let program = vec![Stmt::Service {
        name: local_svc,
        decls: vec![Decl::DefDecl {
            name: local_def,
            ty: None,
            is_pub: false,
            val: Expr::MemberAccess {
                service_name: ghost_svc,
                member_name: ghost_member,
            },
        }],
    }];
    let mut classes = Env::new(None);
    let res = check(&program, &mut classes);
    assert_eq!(res, Err(Error::UnboundVariable(ghost_svc)))
}

/// Verify that a one-element positional row is accepted for a one-column table
#[test]
fn test_insert_single_column_positional_row() {
    let mut classes = Env::new(None);
    let mut interner = Interner::new();
    let name_s = interner.insert("s");
    let name_t = interner.insert("t");
    let col_a = interner.insert("a");
    let program = vec![
        Stmt::Service {
            name: name_s,
            decls: vec![Decl::TableDecl {
                name: name_t,
                fields: vec![Field {
                    name: col_a,
                    ty: TableType::Int,
                }],
            }],
        },
        Stmt::Test {
            service_name: name_s,
            stmts: vec![ActionStmt::Insert {
                row: Expr::Tuple {
                    val: vec![Expr::Literal {
                        val: Value::Int { val: 7 },
                    }],
                },
                table_name: name_t,
            }],
        },
    ];
    let res = check(&program, &mut classes);
    assert!(
        res.is_ok(),
        "insert {{7}} into one-column table rejected: {:?}",
        res
    );
}

/// Type-check `insert row into t`, where `t` has the given columns. The insert
/// is either in an `@test` block or inside a service action (`in_action`).
fn check_insert(
    interner: &mut Interner,
    cols: Vec<(&str, TableType)>,
    row: Expr,
    in_action: bool,
) -> Result<(), Error> {
    let name_s = interner.insert("s");
    let name_t = interner.insert("t");
    let fields = cols
        .into_iter()
        .map(|(name, ty)| Field {
            name: interner.insert(name),
            ty,
        })
        .collect();
    let mut decls = vec![Decl::TableDecl {
        name: name_t,
        fields,
    }];
    let stmts = vec![ActionStmt::Insert {
        row,
        table_name: name_t,
    }];
    let mut program = Vec::new();
    if in_action {
        decls.push(Decl::DefDecl {
            name: interner.insert("go"),
            ty: None,
            is_pub: false,
            val: Expr::Action(stmts),
        });
        program.push(Stmt::Service {
            name: name_s,
            decls,
        });
    } else {
        program.push(Stmt::Service {
            name: name_s,
            decls,
        });
        program.push(Stmt::Test {
            service_name: name_s,
            stmts,
        });
    }
    let mut classes = Env::new(None);
    check(&program, &mut classes)
}

fn lit(val: Value) -> Expr {
    Expr::Literal { val }
}

fn named(name: Symbol, value: Expr) -> Expr {
    Expr::KeyVal {
        name,
        value: Box::new(value),
    }
}

fn tuple(val: Vec<Expr>) -> Expr {
    Expr::Tuple { val }
}

/// The Debug text of an `InvalidInsertRow` error, which carries the reason.
/// Matched on the text so this module still compiles on commits without the variant.
fn insert_reason(res: Result<(), Error>) -> String {
    match res {
        Err(e @ Error::InvalidInsertRow { .. }) => e.to_string(),
        other => panic!("expected InvalidInsertRow, got {:?}", other),
    }
}

/// Verify that every accepted row shape type checks, in a test block and in an action
#[test]
fn test_insert_accepts_valid_rows() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let b = i.insert("b");
    let one = || vec![("a", TableType::Int)];
    let two = || vec![("a", TableType::Int), ("b", TableType::Int)];
    for in_action in [false, true] {
        assert!(check_insert(&mut i, one(), lit(Value::Int { val: 7 }), in_action).is_ok());
        assert!(check_insert(
            &mut i,
            one(),
            tuple(vec![named(a, lit(Value::Int { val: 7 }))]),
            in_action
        )
        .is_ok());
        assert!(check_insert(
            &mut i,
            two(),
            tuple(vec![lit(Value::Int { val: 7 }), lit(Value::Int { val: 8 })]),
            in_action
        )
        .is_ok());
        assert!(check_insert(
            &mut i,
            two(),
            tuple(vec![
                named(b, lit(Value::Int { val: 8 })),
                named(a, lit(Value::Int { val: 7 })),
            ]),
            in_action
        )
        .is_ok());
    }
    // A one-element positional row is accepted for a one-column table in an action too
    assert!(check_insert(&mut i, one(), tuple(vec![lit(Value::Int { val: 7 })]), true).is_ok());
}

/// Verify that a value of the wrong type for a column is rejected, in every row shape
#[test]
fn test_insert_rejects_type_mismatch() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let s = || Value::String {
        val: "x".to_string(),
    };
    let one = || vec![("a", TableType::Int)];
    let two = || vec![("a", TableType::Int), ("b", TableType::Int)];
    let cases = [
        check_insert(&mut i, one(), tuple(vec![lit(s())]), false),
        check_insert(&mut i, one(), tuple(vec![named(a, lit(s()))]), false),
        check_insert(&mut i, one(), lit(s()), false),
        check_insert(
            &mut i,
            two(),
            tuple(vec![lit(s()), lit(Value::Bool { val: true })]),
            false,
        ),
        check_insert(&mut i, one(), tuple(vec![lit(s())]), true),
    ];
    for res in cases {
        let r = insert_reason(res);
        assert!(
            r.contains("type mismatch: expected int, found string"),
            "{}",
            r
        );
        assert!(r.contains("column '"), "{}", r);
    }
}

/// Verify that an empty row is accepted only for a table with no columns
#[test]
fn test_insert_empty_row() {
    let mut i = Interner::new();
    assert!(check_insert(&mut i, vec![], tuple(vec![]), false).is_ok());
    assert!(check_insert(&mut i, vec![], tuple(vec![]), true).is_ok());
    let r = insert_reason(check_insert(
        &mut i,
        vec![("a", TableType::Int)],
        tuple(vec![]),
        false,
    ));
    assert!(r.contains("expected 1 positional values, found 0"), "{}", r);
}

/// Verify that diagnostics render field names through the interner
#[test]
fn test_insert_reason_names_fields() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let res = check_insert(
        &mut i,
        vec![("a", TableType::Int), ("b", TableType::Int)],
        tuple(vec![named(a, lit(Value::Int { val: 7 }))]),
        false,
    );
    match res {
        Err(Error::InvalidInsertRow { reason, .. }) => {
            let msg = reason.render(&|s| i.get(s).to_string());
            assert_eq!(msg, "missing field 'b'");
        }
        other => panic!("expected InvalidInsertRow, got {:?}", other),
    }
}

/// Verify that a named row with a field the table does not have is rejected
#[test]
fn test_insert_rejects_unknown_field() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let b = i.insert("b");
    let c = i.insert("c");
    let one = || vec![("a", TableType::Int)];
    let two = || vec![("a", TableType::Int), ("b", TableType::Int)];
    let r = insert_reason(check_insert(
        &mut i,
        one(),
        tuple(vec![named(b, lit(Value::Int { val: 7 }))]),
        false,
    ));
    assert!(r.contains("unknown field"), "{}", r);
    let r = insert_reason(check_insert(
        &mut i,
        two(),
        tuple(vec![
            named(a, lit(Value::Int { val: 7 })),
            named(c, lit(Value::Int { val: 8 })),
        ]),
        true,
    ));
    assert!(r.contains("unknown field"), "{}", r);
}

/// Verify that a named row that leaves out a column is rejected
#[test]
fn test_insert_rejects_missing_field() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let r = insert_reason(check_insert(
        &mut i,
        vec![("a", TableType::Int), ("b", TableType::Int)],
        tuple(vec![named(a, lit(Value::Int { val: 7 }))]),
        false,
    ));
    assert!(r.contains("missing field"), "{}", r);
}

/// Verify that a named row that repeats a column is rejected
#[test]
fn test_insert_rejects_duplicate_field() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let r = insert_reason(check_insert(
        &mut i,
        vec![("a", TableType::Int)],
        tuple(vec![
            named(a, lit(Value::Int { val: 7 })),
            named(a, lit(Value::Int { val: 8 })),
        ]),
        false,
    ));
    assert!(r.contains("duplicate field"), "{}", r);
}

/// Verify that a row mixing named and positional values is rejected
#[test]
fn test_insert_rejects_mixed_named_and_positional() {
    let mut i = Interner::new();
    let a = i.insert("a");
    let r = insert_reason(check_insert(
        &mut i,
        vec![("a", TableType::Int), ("b", TableType::Int)],
        tuple(vec![
            named(a, lit(Value::Int { val: 7 })),
            lit(Value::Int { val: 8 }),
        ]),
        false,
    ));
    assert!(r.contains("mixes named and positional"), "{}", r);
}

/// Verify that a positional row whose length differs from the column count is rejected
#[test]
fn test_insert_rejects_positional_arity_mismatch() {
    let mut i = Interner::new();
    let two = || vec![("a", TableType::Int), ("b", TableType::Int)];
    let r = insert_reason(check_insert(
        &mut i,
        two(),
        tuple(vec![lit(Value::Int { val: 7 })]),
        false,
    ));
    assert!(r.contains("expected 2 positional values, found 1"), "{}", r);
    let r = insert_reason(check_insert(
        &mut i,
        two(),
        tuple(vec![
            lit(Value::Int { val: 7 }),
            lit(Value::Int { val: 8 }),
            lit(Value::Int { val: 9 }),
        ]),
        true,
    ));
    assert!(r.contains("expected 2 positional values, found 3"), "{}", r);
}

/// A list literal is a positional row when its length and element types match the columns
#[test]
fn test_insert_accepts_and_rejects_list_rows() {
    let mut i = Interner::new();
    let one = || vec![("a", TableType::Int)];
    let two = || vec![("a", TableType::Int), ("b", TableType::Int)];
    let list = |vals: Vec<i32>| {
        Expr::List(
            vals.into_iter()
                .map(|v| lit(Value::Int { val: v }))
                .collect(),
        )
    };
    for in_action in [false, true] {
        assert!(check_insert(&mut i, two(), list(vec![1, 2]), in_action).is_ok());
        assert!(check_insert(&mut i, one(), list(vec![7]), in_action).is_ok());
        let r = insert_reason(check_insert(&mut i, two(), list(vec![1]), in_action));
        assert!(r.contains("expected a row of type"), "{}", r);
        let s = Value::String {
            val: "x".to_string(),
        };
        let bad = Expr::List(vec![lit(Value::Int { val: 1 }), lit(s)]);
        let r = insert_reason(check_insert(&mut i, two(), bad, in_action));
        assert!(
            r.contains("(position 2): type mismatch: expected int, found string"),
            "{}",
            r
        );
    }
}

/// A brace literal with named elements is a record: it cannot mix with
/// positional elements, and it cannot be checked against a tuple type.
#[test]
fn test_brace_literal_records_are_not_tuples() {
    const MIXED: &str = "a brace literal cannot mix named and positional values.";
    let cases = [
        ("service s { pub def mixed = {f: 1, 2}; }", MIXED),
        (
            "service s { pub def mixed: (int, int) = {f: 1, 2}; }",
            MIXED,
        ),
        (
            "service s { pub def rec_as_tup: (int, int) = {a: 1, b: 2}; }",
            "type mismatch: expected (int, int), found",
        ),
    ];
    for (src, expected) in cases {
        match check_source(src) {
            Ok(()) => panic!("accepted by type checking: {src}"),
            Err(msg) => assert!(
                msg.contains(expected),
                "wrong error for {src}: expected `{expected}`, got `{msg}`"
            ),
        }
    }
}

/// Type-check a whole program from source, as the node does, and return the
/// user-visible error text.
fn check_source(src: &str) -> Result<(), String> {
    let mut interner = Interner::new();
    let mut ast = crate::runtime::parser::parse_string(src, &mut interner).expect("program parses");
    crate::runtime::node::check_program(&mut ast)
        .map(|_| ())
        .map_err(|e| e.message(&interner))
}

/// A program with table `t` of the given columns and a test block running `stmts`.
fn source_insert(cols: &str, stmts: &str) -> String {
    format!("service s {{ table t {{ {cols} }}; }} @test(s) {{ {stmts} }}")
}

/// Verify that inferred rows (variables, calls and records) are accepted when their fields or values match the columns
#[test]
fn test_insert_accepts_inferred_rows() {
    let two = "a: int, b: int,";
    for stmts in [
        "let r = {b: 2, a: 1}; insert r into t",
        "let r = {1, 2}; insert r into t",
        "let f = fn () => {1, 2}; insert f() into t",
    ] {
        assert_eq!(check_source(&source_insert(two, stmts)), Ok(()), "{stmts}");
    }
    assert_eq!(
        check_source("service s { table t { }; } @test(s) { insert {} into t }"),
        Ok(())
    );
    assert_eq!(
        check_source("service s { table t { }; } @test(s) { insert [] into t }"),
        Ok(())
    );
    assert_eq!(
        check_source(&source_insert("a: int,", "let r = 7; insert r into t")),
        Ok(())
    );
    assert_eq!(
        check_source(&source_insert("a: int,", "let r = {a: 7}; insert r into t")),
        Ok(())
    );
}

/// Verify that inferred rows that do not fit the table report the mismatch by name and position
#[test]
fn test_insert_inferred_row_diagnostics() {
    let prefix = "type check error: insert into table 't': ";
    let two = "a: int, b: string,";
    let cases = [
        (
            "let r = {1, 2}; insert r into t",
            "column 'b' (position 2): type mismatch: expected string, found int.",
        ),
        (
            "let r = {a: 1, b: 2}; insert r into t",
            "column 'b': type mismatch: expected string, found int.",
        ),
        ("let r = {a: 1}; insert r into t", "missing field 'b'."),
        (
            "let r = {a: 1, b: \"x\", c: 2}; insert r into t",
            "unknown field 'c'.",
        ),
        (
            "let r = {a: 1, b: {x: 2}}; insert r into t",
            "column 'b': type mismatch: expected string, found {x: int}.",
        ),
        (
            "let r = [1]; insert r into t",
            "expected a row of type {a: int, b: string}, found int list.",
        ),
        (
            "let f = fn () => {1, 2, 3}; insert f() into t",
            "expected 2 positional values, found 3.",
        ),
    ];
    for (stmts, expected) in cases {
        assert_eq!(
            check_source(&source_insert(two, stmts)),
            Err(format!("{prefix}{expected}")),
            "{stmts}"
        );
    }
    assert_eq!(
        check_source(&source_insert("a: int,", "let r = \"x\"; insert r into t")),
        Err(format!(
            "{prefix}column 'a': type mismatch: expected int, found string."
        ))
    );
}

/// Verify that an action can assign only to a var of its service, in a
/// service or a test block (#293). An assignment always writes the member,
/// even through a local of the same name, so it is checked against the
/// member: not a def, whose value comes from its expression, and not a name
/// that is only a local, such as one bound by `let`, which can't be written
#[test]
fn test_assign_only_to_vars() {
    let to_def = Err("type check error: cannot assign to def 'd' in service 's'.".to_string());
    let to_local =
        Err("type check error: cannot assign to 'z': it is not a var of service 's'.".to_string());
    let service = "service s { var x = 1; def d = x + 1;";
    for (body, expected) in [
        ("pub def bump = action { d = 10; }; }", &to_def),
        ("pub def f = action { let d = 1; d = 2; }; }", &to_def),
        ("} @test(s) { d = 10; }", &to_def),
        ("pub def f = action { let z = 1; z = 2; }; }", &to_local),
        ("} @test(s) { let z = 1; z = 2; }", &to_local),
        (
            "pub def f = action { for z in [1, 2] { z = 3; } }; }",
            &to_local,
        ),
    ] {
        assert_eq!(
            &check_source(&format!("{service} {body}")),
            expected,
            "{body}"
        );
    }
    for body in [
        "pub def setx = action { x = 5; }; }",
        "} @test(s) { x = 5; }",
        // The local only shadows the member for reads; the write goes to the
        // member, at the member's type
        "pub def f = action { let x = \"a\"; x = 5; }; }",
    ] {
        assert_eq!(check_source(&format!("{service} {body}")), Ok(()), "{body}");
    }
    // ...so a value of the local's type, not the member's, is a mismatch
    assert_eq!(
        check_source(&format!(
            "{service} pub def f = action {{ let x = \"a\"; x = \"b\"; }}; }}"
        )),
        Err("type check error: type mismatch: expected int, found string.".to_string())
    );
    // A table is a writable member too
    assert_eq!(
        check_source("service s { table t { a: int, }; } @test(s) { t = []; }"),
        Ok(())
    );
}
