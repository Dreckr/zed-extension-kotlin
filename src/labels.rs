use zed_extension_api::{
    lsp::{Completion, CompletionKind, Symbol, SymbolKind},
    CodeLabel, CodeLabelSpan,
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct CompletionInput<'a> {
    pub label: &'a str,
    pub kind: Option<CompletionKind>,
    pub detail: Option<&'a str>,
    pub label_detail: Option<&'a str>,
    pub label_description: Option<&'a str>,
}

pub fn format_completion_label(completion: &Completion) -> Option<CodeLabel> {
    let input = CompletionInput {
        label: &completion.label,
        kind: completion.kind,
        detail: completion.detail.as_deref(),
        label_detail: completion
            .label_details
            .as_ref()
            .and_then(|d| d.detail.as_deref()),
        label_description: completion
            .label_details
            .as_ref()
            .and_then(|d| d.description.as_deref()),
    };
    format_completion_input(&input)
}

pub(crate) fn split_signature_and_qualifier(detail: &str) -> (&str, &str) {
    if detail.starts_with('(') {
        if let Some(end) = find_balanced_close(detail, 0, '(', ')') {
            return (&detail[..=end], &detail[end + 1..]);
        }
        return ("", detail);
    }

    if let Some(brace_offset) = detail.find('{') {
        if detail[..brace_offset].bytes().all(|b| b == b' ') {
            if let Some(end) = find_balanced_close(detail, brace_offset, '{', '}') {
                return (&detail[..=end], &detail[end + 1..]);
            }
        }
    }

    ("", detail)
}

fn find_balanced_close(s: &str, start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_double_quote = false;
    let mut in_single_quote = false;
    let mut escaped = false;

    for (offset, ch) in s[start..].char_indices() {
        if in_double_quote || in_single_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if in_double_quote && ch == '"' {
                in_double_quote = false;
            } else if in_single_quote && ch == '\'' {
                in_single_quote = false;
            }
            continue;
        }

        if ch == '"' {
            in_double_quote = true;
        } else if ch == '\'' {
            in_single_quote = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(start + offset);
            }
        }
    }
    None
}

pub(crate) fn format_completion_input(input: &CompletionInput<'_>) -> Option<CodeLabel> {
    let label = input.label;
    if label.is_empty() {
        return None;
    }
    let kind = input.kind?;

    if matches!(kind, CompletionKind::Keyword) {
        return Some(CodeLabel {
            code: String::new(),
            spans: vec![CodeLabelSpan::literal(label, Some("keyword".to_string()))],
            filter_range: (0..label.len()).into(),
        });
    }

    let label_detail = input.label_detail.filter(|s| !s.trim().is_empty());
    let label_description = input.label_description.filter(|s| !s.trim().is_empty());
    if label_detail.is_some() || label_description.is_some() {
        format_with_label_details(label, kind, label_detail, label_description)
    } else {
        let detail = input.detail.map(str::trim).filter(|s| !s.is_empty())?;
        format_with_legacy_detail(label, kind, detail)
    }
}

fn format_with_label_details(
    label: &str,
    kind: CompletionKind,
    label_detail: Option<&str>,
    label_description: Option<&str>,
) -> Option<CodeLabel> {
    let ret_or_type = label_description.map(str::trim).filter(|s| !s.is_empty());

    match kind {
        CompletionKind::Function | CompletionKind::Method | CompletionKind::Operator => {
            let (sig_part, trailing) = label_detail
                .map(split_signature_and_qualifier)
                .unwrap_or(("", ""));
            if sig_part.is_empty() && ret_or_type.is_none() && trailing.is_empty() {
                return None;
            }

            let prefix_len = "fun ".len();
            let mut spans = Vec::new();
            let code = if sig_part.starts_with('(') {
                let code = match ret_or_type {
                    Some(ret) => format!("fun {label}{sig_part}: {ret}"),
                    None => format!("fun {label}{sig_part}"),
                };
                spans.push(CodeLabelSpan::code_range(prefix_len..code.len()));
                code
            } else if let Some(open_idx) = sig_part.find('{').filter(|_| sig_part.ends_with('}')) {
                // Parse trailing-lambda parameter list inside valid `fun label(params): Ret`
                // syntax so Tree-sitter highlights parameter names and types cleanly.
                let open_prefix = &sig_part[..=open_idx];
                let inner_raw = &sig_part[open_idx + 1..sig_part.len() - 1];
                let inner_trimmed = inner_raw.trim();
                let leading_ws = &inner_raw[..inner_raw.len() - inner_raw.trim_start().len()];
                let trailing_ws = &inner_raw[inner_raw.trim_end().len()..];

                let name_end = prefix_len + label.len();
                let inner_start = name_end + "(".len();
                let inner_end = inner_start + inner_trimmed.len();
                let ret_start = inner_end + ")".len();
                let code = match ret_or_type {
                    Some(ret) => format!("fun {label}({inner_trimmed}): {ret}"),
                    None => format!("fun {label}({inner_trimmed})"),
                };

                spans.push(CodeLabelSpan::code_range(prefix_len..name_end));
                spans.push(CodeLabelSpan::literal(
                    format!("{open_prefix}{leading_ws}"),
                    None,
                ));
                if !inner_trimmed.is_empty() {
                    spans.push(CodeLabelSpan::code_range(inner_start..inner_end));
                }
                spans.push(CodeLabelSpan::literal(format!("{trailing_ws}}}"), None));
                if ret_or_type.is_some() {
                    spans.push(CodeLabelSpan::code_range(ret_start..code.len()));
                }
                code
            } else {
                let name_end = prefix_len + label.len();
                match ret_or_type {
                    Some(ret) => {
                        let ret_start = name_end + "()".len();
                        let code = format!("fun {label}(): {ret}");
                        spans.push(CodeLabelSpan::code_range(prefix_len..name_end));
                        spans.push(CodeLabelSpan::code_range(ret_start..code.len()));
                        code
                    }
                    None => {
                        let code = format!("fun {label}()");
                        spans.push(CodeLabelSpan::code_range(prefix_len..name_end));
                        code
                    }
                }
            };

            if !trailing.is_empty() {
                spans.push(CodeLabelSpan::literal(trailing, None));
            }

            Some(CodeLabel {
                code,
                spans,
                filter_range: (0..label.len()).into(),
            })
        }
        CompletionKind::Constructor => {
            let (sig_part, trailing) = label_detail
                .map(split_signature_and_qualifier)
                .unwrap_or(("", ""));
            if sig_part.is_empty() && trailing.is_empty() && ret_or_type.is_none() {
                return None;
            }

            let mut spans = Vec::new();
            let code = if sig_part.starts_with('(') {
                let code = format!("fun {label}{sig_part}");
                spans.push(CodeLabelSpan::code_range("fun ".len()..code.len()));
                code
            } else {
                let code = format!("class {label}");
                spans.push(CodeLabelSpan::code_range("class ".len()..code.len()));
                if !sig_part.is_empty() {
                    spans.push(CodeLabelSpan::literal(sig_part, None));
                }
                code
            };

            if !trailing.is_empty() {
                spans.push(CodeLabelSpan::literal(trailing, None));
            } else if let Some(desc) = ret_or_type {
                spans.push(CodeLabelSpan::literal(format_qualifier(desc), None));
            }

            Some(CodeLabel {
                code,
                spans,
                filter_range: (0..label.len()).into(),
            })
        }
        CompletionKind::Property
        | CompletionKind::Field
        | CompletionKind::Variable
        | CompletionKind::Constant
        | CompletionKind::EnumMember => {
            let extra = label_detail.filter(|s| !s.trim().is_empty());
            if ret_or_type.is_none() && extra.is_none() {
                return None;
            }

            let code = match ret_or_type {
                Some(ty) => format!("val {label}: {ty}"),
                None => format!("val {label}"),
            };
            let mut spans = vec![CodeLabelSpan::code_range("val ".len()..code.len())];
            if let Some(extra) = extra {
                spans.push(CodeLabelSpan::literal(extra, None));
            }
            Some(CodeLabel {
                code,
                spans,
                filter_range: (0..label.len()).into(),
            })
        }
        CompletionKind::Class
        | CompletionKind::Interface
        | CompletionKind::Struct
        | CompletionKind::Enum
        | CompletionKind::TypeParameter => {
            let extra = label_detail.filter(|s| !s.trim().is_empty());
            if extra.is_none() && ret_or_type.is_none() {
                return None;
            }

            let code = format!("class {label}");
            let mut spans = vec![CodeLabelSpan::code_range("class ".len()..code.len())];
            if let Some(extra) = extra {
                spans.push(CodeLabelSpan::literal(extra, None));
            }
            if let Some(desc) = ret_or_type {
                spans.push(CodeLabelSpan::literal(format_qualifier(desc), None));
            }
            Some(CodeLabel {
                code,
                spans,
                filter_range: (0..label.len()).into(),
            })
        }
        _ => None,
    }
}

fn starts_with_identifier_boundary(s: &str, ident: &str) -> bool {
    s.strip_prefix(ident)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_'))
}

fn looks_like_declaration(detail: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "val ",
        "var ",
        "fun ",
        "const ",
        "override ",
        "lateinit ",
        "private ",
        "protected ",
        "internal ",
        "public ",
        "open ",
        "abstract ",
        "final ",
        "suspend ",
        "inline ",
        "operator ",
        "infix ",
        "tailrec ",
        "external ",
    ];
    PREFIXES.iter().any(|p| detail.starts_with(p))
}

fn format_with_legacy_detail(
    label: &str,
    kind: CompletionKind,
    detail: &str,
) -> Option<CodeLabel> {
    match kind {
        CompletionKind::Function
        | CompletionKind::Method
        | CompletionKind::Operator
        | CompletionKind::Constructor => {
            if detail.starts_with('(') {
                let code = format!("fun {label}{detail}");
                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range("fun ".len()..code.len())],
                    code,
                    filter_range: (0..label.len()).into(),
                })
            } else if let Some(after_fun) = detail.strip_prefix("fun ") {
                if starts_with_identifier_boundary(after_fun, label) {
                    let code = detail.to_string();
                    Some(CodeLabel {
                        spans: vec![CodeLabelSpan::code_range("fun ".len()..code.len())],
                        code,
                        filter_range: (0..label.len()).into(),
                    })
                } else {
                    let code = format!("fun {label}()");
                    let name_end = "fun ".len() + label.len();
                    Some(CodeLabel {
                        spans: vec![
                            CodeLabelSpan::code_range("fun ".len()..name_end),
                            CodeLabelSpan::literal(format!("  {detail}"), None),
                        ],
                        code,
                        filter_range: (0..label.len()).into(),
                    })
                }
            } else {
                let code = format!("fun {label}()");
                let name_end = "fun ".len() + label.len();
                Some(CodeLabel {
                    spans: vec![
                        CodeLabelSpan::code_range("fun ".len()..name_end),
                        CodeLabelSpan::literal(format!("  {detail}"), None),
                    ],
                    code,
                    filter_range: (0..label.len()).into(),
                })
            }
        }
        CompletionKind::Property
        | CompletionKind::Field
        | CompletionKind::Variable
        | CompletionKind::Constant
        | CompletionKind::EnumMember => {
            if let Some(rest) = detail
                .strip_prefix("val ")
                .or_else(|| detail.strip_prefix("var "))
            {
                if starts_with_identifier_boundary(rest, label) {
                    let prefix_len = detail.len() - rest.len();
                    let code = detail.to_string();
                    Some(CodeLabel {
                        spans: vec![CodeLabelSpan::code_range(prefix_len..code.len())],
                        code,
                        filter_range: (0..label.len()).into(),
                    })
                } else {
                    let code = format!("val {label}");
                    Some(CodeLabel {
                        spans: vec![
                            CodeLabelSpan::code_range("val ".len()..code.len()),
                            CodeLabelSpan::literal(format!("  {detail}"), None),
                        ],
                        code,
                        filter_range: (0..label.len()).into(),
                    })
                }
            } else if looks_like_declaration(detail) {
                let code = format!("val {label}");
                Some(CodeLabel {
                    spans: vec![
                        CodeLabelSpan::code_range("val ".len()..code.len()),
                        CodeLabelSpan::literal(format!("  {detail}"), None),
                    ],
                    code,
                    filter_range: (0..label.len()).into(),
                })
            } else {
                let ty = detail.strip_prefix(':').map(str::trim).unwrap_or(detail);
                if ty.is_empty() {
                    return None;
                }
                let code = format!("val {label}: {ty}");
                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range("val ".len()..code.len())],
                    code,
                    filter_range: (0..label.len()).into(),
                })
            }
        }
        CompletionKind::Class
        | CompletionKind::Interface
        | CompletionKind::Struct
        | CompletionKind::Enum
        | CompletionKind::TypeParameter => {
            let code = format!("class {label}");
            Some(CodeLabel {
                spans: vec![
                    CodeLabelSpan::code_range("class ".len()..code.len()),
                    CodeLabelSpan::literal(format_qualifier(detail), None),
                ],
                code,
                filter_range: (0..label.len()).into(),
            })
        }
        _ => None,
    }
}

fn format_qualifier(raw: &str) -> String {
    if raw.starts_with(' ') {
        raw.to_string()
    } else if raw.starts_with('(') {
        format!(" {raw}")
    } else {
        format!(" ({raw})")
    }
}

pub fn format_symbol_label(symbol: &Symbol) -> Option<CodeLabel> {
    let name = symbol.name.as_str();
    if name.is_empty() {
        return None;
    }

    match symbol.kind {
        SymbolKind::Class | SymbolKind::Struct | SymbolKind::TypeParameter => {
            Some(prefixed_symbol("class ", name))
        }
        SymbolKind::Interface => Some(prefixed_symbol("interface ", name)),
        SymbolKind::Enum => Some(prefixed_symbol("enum class ", name)),
        SymbolKind::Object | SymbolKind::Module | SymbolKind::Package | SymbolKind::Namespace => {
            Some(prefixed_symbol("object ", name))
        }
        SymbolKind::Function | SymbolKind::Method | SymbolKind::Operator => {
            let prefix = "fun ";
            let display_end = prefix.len() + name.len();
            let code = if name.contains('(') {
                format!("{prefix}{name}")
            } else {
                format!("{prefix}{name}()")
            };
            Some(CodeLabel {
                code,
                spans: vec![CodeLabelSpan::code_range(0..display_end)],
                filter_range: (prefix.len()..display_end).into(),
            })
        }
        SymbolKind::Constructor => {
            if let Some(params) = name.strip_prefix("<init>") {
                if params.is_empty() || params.starts_with('(') {
                    let wrapper_prefix = "class _ { ";
                    let keyword = "constructor";
                    let code = if params.is_empty() {
                        format!("{wrapper_prefix}{keyword}() }}")
                    } else {
                        format!("{wrapper_prefix}{keyword}{params} }}")
                    };
                    let start = wrapper_prefix.len();
                    let end = start + keyword.len() + params.len();
                    return Some(CodeLabel {
                        code,
                        spans: vec![CodeLabelSpan::code_range(start..end)],
                        filter_range: (0..(end - start)).into(),
                    });
                }
            }
            Some(prefixed_symbol("constructor ", name))
        }
        SymbolKind::Property | SymbolKind::Field | SymbolKind::Variable => {
            Some(prefixed_symbol("val ", name))
        }
        SymbolKind::Constant => Some(prefixed_symbol("const val ", name)),
        SymbolKind::EnumMember => {
            let prefix = "enum class _ { ";
            let code = format!("{prefix}{name} }}");
            let start = prefix.len();
            let end = start + name.len();
            Some(CodeLabel {
                spans: vec![CodeLabelSpan::code_range(start..end)],
                code,
                filter_range: (0..name.len()).into(),
            })
        }
        _ => None,
    }
}

fn prefixed_symbol(prefix: &str, name: &str) -> CodeLabel {
    let code = format!("{prefix}{name}");
    let end = code.len();
    CodeLabel {
        code,
        spans: vec![CodeLabelSpan::code_range(0..end)],
        filter_range: (prefix.len()..end).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_and_validate(label: &CodeLabel) -> (String, String) {
        let mut rendered = String::new();
        for span in &label.spans {
            match span {
                CodeLabelSpan::CodeRange(range) => {
                    let start = range.start as usize;
                    let end = range.end as usize;
                    assert!(
                        start <= end && end <= label.code.len(),
                        "CodeRange {start}..{end} out of bounds for code {:?}",
                        label.code
                    );
                    assert!(
                        label.code.is_char_boundary(start) && label.code.is_char_boundary(end),
                        "CodeRange {start}..{end} not on char boundary for code {:?}",
                        label.code
                    );
                    rendered.push_str(&label.code[start..end]);
                }
                CodeLabelSpan::Literal(lit) => {
                    rendered.push_str(&lit.text);
                }
            }
        }

        let f_start = label.filter_range.start as usize;
        let f_end = label.filter_range.end as usize;
        assert!(
            f_start <= f_end && f_end <= rendered.len(),
            "filter_range {f_start}..{f_end} out of bounds for rendered {rendered:?}"
        );
        assert!(
            rendered.is_char_boundary(f_start) && rendered.is_char_boundary(f_end),
            "filter_range {f_start}..{f_end} not on char boundary for rendered {rendered:?}"
        );
        let filtered = rendered[f_start..f_end].to_string();
        (rendered, filtered)
    }

    #[test]
    fn split_signature_and_qualifier_handles_parens_lambdas_literals_and_qualifiers() {
        assert_eq!(
            split_signature_and_qualifier("(times: Int)"),
            ("(times: Int)", "")
        );
        assert_eq!(
            split_signature_and_qualifier("(prefix: String) for Greeter in demo"),
            ("(prefix: String)", " for Greeter in demo")
        );
        assert_eq!(
            split_signature_and_qualifier(" { block: (Int) -> Unit }"),
            (" { block: (Int) -> Unit }", "")
        );
        assert_eq!(
            split_signature_and_qualifier(" { block: (Int) -> Unit } for Greeter in demo"),
            (" { block: (Int) -> Unit }", " for Greeter in demo")
        );
        assert_eq!(
            split_signature_and_qualifier("(block: (Int) -> Unit)"),
            ("(block: (Int) -> Unit)", "")
        );
        assert_eq!(
            split_signature_and_qualifier("(map: Map<String, List<(Int) -> Unit>>)"),
            ("(map: Map<String, List<(Int) -> Unit>>)", "")
        );
        assert_eq!(
            split_signature_and_qualifier(r#"(sep: String = ")") for Formatter in demo"#),
            (r#"(sep: String = ")")"#, " for Formatter in demo")
        );
        assert_eq!(
            split_signature_and_qualifier(r#"(c: Char = ')', s: String = "\")") in demo"#),
            (r#"(c: Char = ')', s: String = "\")")"#, " in demo")
        );
        assert_eq!(split_signature_and_qualifier(" (demo)"), ("", " (demo)"));
        assert_eq!(
            split_signature_and_qualifier("(unclosed"),
            ("", "(unclosed")
        );
    }

    #[test]
    fn formats_ils_method_operator_trailing_lambda_and_extension_function() {
        let method = format_completion_input(&CompletionInput {
            label: "greet",
            kind: Some(CompletionKind::Method),
            detail: None,
            label_detail: Some("(times: Int)"),
            label_description: Some("String"),
        })
        .expect("method label");
        let (rendered, filtered) = render_and_validate(&method);
        assert_eq!(rendered, "greet(times: Int): String");
        assert_eq!(filtered, "greet");
        assert_eq!(method.code, "fun greet(times: Int): String");

        let operator = format_completion_input(&CompletionInput {
            label: "equals",
            kind: Some(CompletionKind::Operator),
            detail: None,
            label_detail: Some("(other: Any?)"),
            label_description: Some("Boolean"),
        })
        .expect("operator label");
        let (rendered, filtered) = render_and_validate(&operator);
        assert_eq!(rendered, "equals(other: Any?): Boolean");
        assert_eq!(filtered, "equals");

        let lambda = format_completion_input(&CompletionInput {
            label: "withBlock",
            kind: Some(CompletionKind::Method),
            detail: None,
            label_detail: Some(" { block: (Int) -> Unit }"),
            label_description: Some("Unit"),
        })
        .expect("trailing lambda label");
        let (rendered, filtered) = render_and_validate(&lambda);
        assert_eq!(rendered, "withBlock { block: (Int) -> Unit }: Unit");
        assert_eq!(filtered, "withBlock");
        assert_eq!(lambda.code, "fun withBlock(block: (Int) -> Unit): Unit");

        let ext = format_completion_input(&CompletionInput {
            label: "extGreet",
            kind: Some(CompletionKind::Function),
            detail: None,
            label_detail: Some("(prefix: String) for Greeter in demo"),
            label_description: Some("String"),
        })
        .expect("extension function label");
        let (rendered, filtered) = render_and_validate(&ext);
        assert_eq!(rendered, "extGreet(prefix: String): String for Greeter in demo");
        assert_eq!(filtered, "extGreet");
        assert_eq!(ext.code, "fun extGreet(prefix: String): String");
        assert_eq!(ext.spans.len(), 2);
        assert!(matches!(ext.spans[0], CodeLabelSpan::CodeRange(_)));
        assert!(matches!(
            &ext.spans[1],
            CodeLabelSpan::Literal(lit) if lit.text == " for Greeter in demo" && lit.highlight_name.is_none()
        ));
    }

    #[test]
    fn formats_ils_property_extension_property_class_constructor_and_keyword() {
        let prop = format_completion_input(&CompletionInput {
            label: "name",
            kind: Some(CompletionKind::Property),
            detail: None,
            label_detail: None,
            label_description: Some("String"),
        })
        .expect("property label");
        let (rendered, filtered) = render_and_validate(&prop);
        assert_eq!(rendered, "name: String");
        assert_eq!(filtered, "name");
        assert_eq!(prop.code, "val name: String");

        let ext_prop = format_completion_input(&CompletionInput {
            label: "displayName",
            kind: Some(CompletionKind::Property),
            detail: None,
            label_detail: Some(" for Greeter in demo"),
            label_description: Some("String"),
        })
        .expect("extension property label");
        let (rendered, filtered) = render_and_validate(&ext_prop);
        assert_eq!(rendered, "displayName: String for Greeter in demo");
        assert_eq!(filtered, "displayName");

        // Blank label_details must fall back to completion.detail instead of shadowing it
        let blank_details = format_completion_input(&CompletionInput {
            label: "count",
            kind: Some(CompletionKind::Property),
            detail: Some("Int"),
            label_detail: Some("   "),
            label_description: Some(""),
        })
        .expect("blank label_details falls back to detail");
        let (rendered, filtered) = render_and_validate(&blank_details);
        assert_eq!(rendered, "count: Int");
        assert_eq!(filtered, "count");

        let cls = format_completion_input(&CompletionInput {
            label: "Greeter",
            kind: Some(CompletionKind::Class),
            detail: None,
            label_detail: Some(" (demo)"),
            label_description: None,
        })
        .expect("class label");
        let (rendered, filtered) = render_and_validate(&cls);
        assert_eq!(rendered, "Greeter (demo)");
        assert_eq!(filtered, "Greeter");
        assert_eq!(cls.code, "class Greeter");

        let enum_member = format_completion_input(&CompletionInput {
            label: "RED",
            kind: Some(CompletionKind::EnumMember),
            detail: None,
            label_detail: None,
            label_description: Some("Color"),
        })
        .expect("enum member label");
        let (rendered, filtered) = render_and_validate(&enum_member);
        assert_eq!(rendered, "RED: Color");
        assert_eq!(filtered, "RED");

        let ctor = format_completion_input(&CompletionInput {
            label: "Greeter",
            kind: Some(CompletionKind::Constructor),
            detail: None,
            label_detail: Some("(name: String)"),
            label_description: None,
        })
        .expect("constructor label");
        let (rendered, filtered) = render_and_validate(&ctor);
        assert_eq!(rendered, "Greeter(name: String)");
        assert_eq!(filtered, "Greeter");

        let kw = format_completion_input(&CompletionInput {
            label: "suspend",
            kind: Some(CompletionKind::Keyword),
            detail: None,
            label_detail: None,
            label_description: None,
        })
        .expect("keyword label");
        let (rendered, filtered) = render_and_validate(&kw);
        assert_eq!(rendered, "suspend");
        assert_eq!(filtered, "suspend");
        assert!(matches!(
            &kw.spans[0],
            CodeLabelSpan::Literal(lit) if lit.highlight_name.as_deref() == Some("keyword")
        ));

        // Non-ASCII completion label
        let unicode = format_completion_input(&CompletionInput {
            label: "überWert",
            kind: Some(CompletionKind::Property),
            detail: None,
            label_detail: None,
            label_description: Some("String"),
        })
        .expect("unicode property");
        let (rendered, filtered) = render_and_validate(&unicode);
        assert_eq!(rendered, "überWert: String");
        assert_eq!(filtered, "überWert");
    }

    #[test]
    fn formats_kotlin_language_server_detail_fallbacks_safely() {
        let fn_params = format_completion_label(&Completion {
            label: "foo".to_string(),
            label_details: None,
            detail: Some("(x: Int): String".to_string()),
            kind: Some(CompletionKind::Function),
            insert_text_format: None,
        })
        .expect("kls function params");
        let (rendered, filtered) = render_and_validate(&fn_params);
        assert_eq!(rendered, "foo(x: Int): String");
        assert_eq!(filtered, "foo");

        let fn_full = format_completion_label(&Completion {
            label: "foo".to_string(),
            label_details: None,
            detail: Some("fun foo(x: Int): String".to_string()),
            kind: Some(CompletionKind::Function),
            insert_text_format: None,
        })
        .expect("kls full fun detail");
        let (rendered, filtered) = render_and_validate(&fn_full);
        assert_eq!(rendered, "foo(x: Int): String");
        assert_eq!(filtered, "foo");

        // Identifier boundary guard: `foo` must not slice into `fun fooBar(): Int`
        let fn_prefix_collision = format_completion_label(&Completion {
            label: "foo".to_string(),
            label_details: None,
            detail: Some("fun fooBar(): Int".to_string()),
            kind: Some(CompletionKind::Function),
            insert_text_format: None,
        })
        .expect("kls fun prefix collision");
        let (rendered, filtered) = render_and_validate(&fn_prefix_collision);
        assert_eq!(rendered, "foo  fun fooBar(): Int");
        assert_eq!(filtered, "foo");

        let suspend_fn = format_completion_label(&Completion {
            label: "fetch".to_string(),
            label_details: None,
            detail: Some("suspend fun fetch(): String".to_string()),
            kind: Some(CompletionKind::Function),
            insert_text_format: None,
        })
        .expect("kls suspend fun");
        let (rendered, filtered) = render_and_validate(&suspend_fn);
        assert_eq!(rendered, "fetch  suspend fun fetch(): String");
        assert_eq!(filtered, "fetch");

        let prop_type = format_completion_label(&Completion {
            label: "bar".to_string(),
            label_details: None,
            detail: Some("Int".to_string()),
            kind: Some(CompletionKind::Property),
            insert_text_format: None,
        })
        .expect("kls property type");
        let (rendered, filtered) = render_and_validate(&prop_type);
        assert_eq!(rendered, "bar: Int");
        assert_eq!(filtered, "bar");

        // Leading colon in type does not duplicate ':'
        let prop_colon = format_completion_label(&Completion {
            label: "bar".to_string(),
            label_details: None,
            detail: Some(": Int".to_string()),
            kind: Some(CompletionKind::Property),
            insert_text_format: None,
        })
        .expect("kls property leading colon");
        let (rendered, filtered) = render_and_validate(&prop_colon);
        assert_eq!(rendered, "bar: Int");
        assert_eq!(filtered, "bar");

        let prop_var = format_completion_label(&Completion {
            label: "bar".to_string(),
            label_details: None,
            detail: Some("var bar: Int".to_string()),
            kind: Some(CompletionKind::Variable),
            insert_text_format: None,
        })
        .expect("kls full var detail");
        let (rendered, filtered) = render_and_validate(&prop_var);
        assert_eq!(rendered, "bar: Int");
        assert_eq!(filtered, "bar");

        // Modifier-prefixed property does not produce `MAX: const val MAX: Int`
        let prop_const = format_completion_label(&Completion {
            label: "MAX".to_string(),
            label_details: None,
            detail: Some("const val MAX: Int".to_string()),
            kind: Some(CompletionKind::Constant),
            insert_text_format: None,
        })
        .expect("kls const val detail");
        let (rendered, filtered) = render_and_validate(&prop_const);
        assert_eq!(rendered, "MAX  const val MAX: Int");
        assert_eq!(filtered, "MAX");

        // Identifier boundary guard on `val barBaz: Int`
        let prop_prefix_collision = format_completion_label(&Completion {
            label: "bar".to_string(),
            label_details: None,
            detail: Some("val barBaz: Int".to_string()),
            kind: Some(CompletionKind::Property),
            insert_text_format: None,
        })
        .expect("kls val prefix collision");
        let (rendered, filtered) = render_and_validate(&prop_prefix_collision);
        assert_eq!(rendered, "bar  val barBaz: Int");
        assert_eq!(filtered, "bar");

        let cls = format_completion_label(&Completion {
            label: "Greeter".to_string(),
            label_details: None,
            detail: Some("demo".to_string()),
            kind: Some(CompletionKind::Class),
            insert_text_format: None,
        })
        .expect("kls class detail");
        let (rendered, filtered) = render_and_validate(&cls);
        assert_eq!(rendered, "Greeter (demo)");
        assert_eq!(filtered, "Greeter");

        let plain = format_completion_label(&Completion {
            label: "plain".to_string(),
            label_details: None,
            detail: None,
            kind: Some(CompletionKind::Text),
            insert_text_format: None,
        });
        assert!(plain.is_none());

        let empty = format_completion_label(&Completion {
            label: String::new(),
            label_details: None,
            detail: Some("Int".to_string()),
            kind: Some(CompletionKind::Property),
            insert_text_format: None,
        });
        assert!(empty.is_none());
    }

    #[test]
    fn formats_symbols_and_guards_parens_init_and_unicode() {
        let cases = [
            (SymbolKind::Class, "Greeter", "class Greeter", "Greeter"),
            (SymbolKind::Struct, "Point", "class Point", "Point"),
            (SymbolKind::TypeParameter, "T", "class T", "T"),
            (SymbolKind::Interface, "Named", "interface Named", "Named"),
            (SymbolKind::Enum, "Color", "enum class Color", "Color"),
            (SymbolKind::Object, "Registry", "object Registry", "Registry"),
            (SymbolKind::Function, "greet", "fun greet", "greet"),
            (SymbolKind::Operator, "plus", "fun plus", "plus"),
            (SymbolKind::Method, "greet(Int)", "fun greet(Int)", "greet(Int)"),
            (SymbolKind::Constructor, "<init>", "constructor", "constructor"),
            (
                SymbolKind::Constructor,
                "<init>(String)",
                "constructor(String)",
                "constructor(String)",
            ),
            (SymbolKind::Constructor, "Greeter", "constructor Greeter", "Greeter"),
            (SymbolKind::Property, "name", "val name", "name"),
            (SymbolKind::Constant, "MAX", "const val MAX", "MAX"),
            (SymbolKind::EnumMember, "RED", "RED", "RED"),
            (SymbolKind::Function, "überFunc", "fun überFunc", "überFunc"),
        ];

        for (kind, name, expected_render, expected_filter) in cases {
            let label = format_symbol_label(&Symbol {
                kind,
                name: name.to_string(),
            })
            .unwrap_or_else(|| panic!("expected label for {kind:?} {name:?}"));
            let (rendered, filtered) = render_and_validate(&label);
            assert_eq!(rendered, expected_render, "for {kind:?} {name:?}");
            assert_eq!(filtered, expected_filter, "for {kind:?} {name:?}");
        }

        // Verify tree-sitter context wrappers for `<init>` and `EnumMember`
        let init_label = format_symbol_label(&Symbol {
            kind: SymbolKind::Constructor,
            name: "<init>".to_string(),
        })
        .unwrap();
        assert_eq!(init_label.code, "class _ { constructor() }");

        let enum_label = format_symbol_label(&Symbol {
            kind: SymbolKind::EnumMember,
            name: "RED".to_string(),
        })
        .unwrap();
        assert_eq!(enum_label.code, "enum class _ { RED }");

        assert!(format_symbol_label(&Symbol {
            kind: SymbolKind::Class,
            name: String::new(),
        })
        .is_none());
        assert!(format_symbol_label(&Symbol {
            kind: SymbolKind::File,
            name: "Main.kt".to_string(),
        })
        .is_none());
    }
}
