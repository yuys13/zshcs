use tower_lsp::lsp_types::{DocumentSymbol, Range, SymbolKind, Url};

use crate::analysis::model::DocumentIndex;
use crate::analysis::parser::parse_document;
use crate::analysis::syntax::range_contains;

/// Orders symbol ranges by start position ascending, then end position descending
/// so enclosing symbols sort before nested symbols.
fn compare_symbol_ranges(a: &Range, b: &Range) -> std::cmp::Ordering {
    a.start
        .line
        .cmp(&b.start.line)
        .then(a.start.character.cmp(&b.start.character))
        .then(b.end.line.cmp(&a.end.line))
        .then(b.end.character.cmp(&a.end.character))
}

/// Builds a hierarchical `DocumentSymbol` tree from a flat list of extracted symbols.
fn build_symbol_tree(mut symbols: Vec<DocumentSymbol>) -> Vec<DocumentSymbol> {
    symbols.sort_by(|a, b| compare_symbol_ranges(&a.range, &b.range));

    let mut root: Vec<DocumentSymbol> = Vec::new();
    let mut stack: Vec<DocumentSymbol> = Vec::new();

    for sym in symbols {
        while let Some(top) = stack.last() {
            if top.kind == SymbolKind::FUNCTION && range_contains(&top.range, &sym.range) {
                break;
            }
            let popped = stack.pop().unwrap();
            if let Some(parent) = stack.last_mut() {
                parent.children.get_or_insert_with(Vec::new).push(popped);
            } else {
                root.push(popped);
            }
        }
        stack.push(sym);
    }

    while let Some(popped) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.children.get_or_insert_with(Vec::new).push(popped);
        } else {
            root.push(popped);
        }
    }

    root
}

/// Extracts document symbols (functions, variables, aliases) from a pre-parsed `DocumentIndex`.
pub fn extract_document_symbols_from_index(index: &DocumentIndex) -> Vec<DocumentSymbol> {
    let mut raw_symbols =
        Vec::with_capacity(index.functions.len() + index.aliases.len() + index.variables.len());

    for func in &index.functions {
        raw_symbols.push(DocumentSymbol {
            name: func.name.clone(),
            detail: Some("()".to_string()),
            kind: SymbolKind::FUNCTION,
            tags: None,
            #[allow(deprecated)]
            deprecated: None,
            range: func.full_range,
            selection_range: func.name_range,
            children: None,
        });
    }

    for alias in &index.aliases {
        raw_symbols.push(DocumentSymbol {
            name: alias.name.clone(),
            detail: alias
                .expansion
                .clone()
                .or_else(|| Some("alias".to_string())),
            kind: SymbolKind::OPERATOR,
            tags: None,
            #[allow(deprecated)]
            deprecated: None,
            range: alias.full_range,
            selection_range: alias.name_range,
            children: None,
        });
    }

    for var in &index.variables {
        raw_symbols.push(DocumentSymbol {
            name: var.name.clone(),
            detail: var.kind.symbol_detail(),
            kind: SymbolKind::VARIABLE,
            tags: None,
            #[allow(deprecated)]
            deprecated: None,
            range: var.full_range,
            selection_range: var.name_range,
            children: None,
        });
    }

    build_symbol_tree(raw_symbols)
}

/// Extracts document symbols (functions, variables, aliases) in a hierarchical tree.
pub fn extract_document_symbols(text: &str, _uri: &Url) -> Vec<DocumentSymbol> {
    let index = parse_document(text);
    extract_document_symbols_from_index(&index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_uri() -> Url {
        Url::parse("file:///test.zsh").unwrap()
    }

    #[test]
    fn test_extract_symbols_empty_document() {
        let uri = dummy_uri();
        let symbols = extract_document_symbols("", &uri);
        assert!(symbols.is_empty());
    }

    #[test]
    fn test_extract_single_function_posix() {
        let uri = dummy_uri();
        let text = r#"
my_func() {
    echo "hello"
}
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let sym = &symbols[0];
        assert_eq!(sym.name, "my_func");
        assert_eq!(sym.kind, SymbolKind::FUNCTION);
        assert_eq!(sym.selection_range.start.line, 1);
        assert_eq!(sym.range.start.line, 1);
        assert_eq!(sym.range.end.line, 3);
    }

    #[test]
    fn test_extract_single_function_keyword() {
        let uri = dummy_uri();
        let text = r#"
function fn_one {
    echo 1
}

function fn_two() {
    echo 2
}
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].name, "fn_one");
        assert_eq!(symbols[0].kind, SymbolKind::FUNCTION);
        assert_eq!(symbols[1].name, "fn_two");
        assert_eq!(symbols[1].kind, SymbolKind::FUNCTION);
    }

    #[test]
    fn test_extract_function_with_brace_on_next_line() {
        let uri = dummy_uri();
        let text = r#"
func_split()
{
    local x=10
}
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let func = &symbols[0];
        assert_eq!(func.name, "func_split");
        assert_eq!(func.range.start.line, 1);
        assert_eq!(func.range.end.line, 4);
        let children = func.children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "x");
        assert_eq!(children[0].kind, SymbolKind::VARIABLE);
    }

    #[test]
    fn test_extract_single_line_function() {
        let uri = dummy_uri();
        let text = r#"hello() { local msg="hi"; echo "$msg"; }"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let func = &symbols[0];
        assert_eq!(func.name, "hello");
        assert_eq!(func.kind, SymbolKind::FUNCTION);
        assert_eq!(func.range.start.line, 0);
        assert_eq!(func.range.end.line, 0);
        let children = func.children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "msg");
        assert_eq!(children[0].kind, SymbolKind::VARIABLE);
    }

    #[test]
    fn test_extract_nested_functions_and_variables_hierarchy() {
        let uri = dummy_uri();
        let text = r#"
GLOBAL_VAR="root"

outer() {
    local outer_var=1

    inner() {
        local inner_var=2
    }

    alias inside_alias='ls -la'
    outer_var+=1
}

alias global_alias='git status'
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 3); // GLOBAL_VAR, outer, global_alias

        // 1. GLOBAL_VAR
        assert_eq!(symbols[0].name, "GLOBAL_VAR");
        assert_eq!(symbols[0].kind, SymbolKind::VARIABLE);

        // 2. outer function
        let outer = &symbols[1];
        assert_eq!(outer.name, "outer");
        assert_eq!(outer.kind, SymbolKind::FUNCTION);
        let outer_children = outer.children.as_ref().unwrap();
        assert_eq!(outer_children.len(), 4); // outer_var, inner, inside_alias, outer_var
        assert_eq!(outer_children[0].name, "outer_var");
        assert_eq!(outer_children[0].kind, SymbolKind::VARIABLE);

        let inner = &outer_children[1];
        assert_eq!(inner.name, "inner");
        assert_eq!(inner.kind, SymbolKind::FUNCTION);
        let inner_children = inner.children.as_ref().unwrap();
        assert_eq!(inner_children.len(), 1);
        assert_eq!(inner_children[0].name, "inner_var");
        assert_eq!(inner_children[0].kind, SymbolKind::VARIABLE);

        assert_eq!(outer_children[2].name, "inside_alias");
        assert_eq!(outer_children[2].kind, SymbolKind::OPERATOR);

        // 3. global_alias
        assert_eq!(symbols[2].name, "global_alias");
        assert_eq!(symbols[2].kind, SymbolKind::OPERATOR);
    }

    #[test]
    fn test_extract_variable_declaration_keywords() {
        let uri = dummy_uri();
        let text = r#"
export EXP_VAR="exported"
typeset -g TYPESET_VAR="global"
local LOC_VAR="local"
declare -r CONST_VAR=42
readonly RO_VAR="readonly"
integer INT_VAR=100
float FLOAT_VAR=3.14
local MULTI_A=1 MULTI_B=2
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "EXP_VAR",
                "TYPESET_VAR",
                "LOC_VAR",
                "CONST_VAR",
                "RO_VAR",
                "INT_VAR",
                "FLOAT_VAR",
                "MULTI_A",
                "MULTI_B"
            ]
        );
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::VARIABLE);
        }
    }

    #[test]
    fn test_extract_alias_simple_and_global() {
        let uri = dummy_uri();
        let text = r#"
alias ll='ls -la'
alias -g G='| grep'
alias gs='git status' gd='git diff'
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["ll", "G", "gs", "gd"]);
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::OPERATOR);
        }
    }

    #[test]
    fn test_extract_multibyte_and_emoji_coordinates() {
        let uri = dummy_uri();
        let text = r#"
# Multibyte Kanji, non-BMP surrogate-pair variable, and emoji function
日本語関数() {
    local 変数="値"
    local 𠮷="yoshi"
}
🍣() { : }
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 2);
        let func = &symbols[0];
        assert_eq!(func.name, "日本語関数");
        assert_eq!(func.kind, SymbolKind::FUNCTION);

        let children = func.children.as_ref().unwrap();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].name, "変数");
        assert_eq!(children[0].kind, SymbolKind::VARIABLE);
        assert_eq!(children[1].name, "𠮷");
        assert_eq!(children[1].kind, SymbolKind::VARIABLE);

        // UTF-16 coordinate assertion for 𠮷 (2 UTF-16 code units)
        assert_eq!(
            children[1].selection_range.end.character - children[1].selection_range.start.character,
            2
        );

        let emoji_func = &symbols[1];
        assert_eq!(emoji_func.name, "🍣");
        assert_eq!(emoji_func.kind, SymbolKind::FUNCTION);
        assert_eq!(
            emoji_func.selection_range.end.character - emoji_func.selection_range.start.character,
            2
        );
    }

    #[test]
    fn test_unclosed_function_tolerance() {
        let uri = dummy_uri();
        let text = r#"
unclosed_func() {
    local a=1
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let func = &symbols[0];
        assert_eq!(func.name, "unclosed_func");
        let children = func.children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "a");
    }

    #[test]
    fn test_comments_and_strings_ignored() {
        let uri = dummy_uri();
        let text = r#"
# ignored_func() { echo "fake"; }
# export FAKE_VAR=1
echo "func_in_string() { echo 1; }"
echo "VAR=123"
REAL_VAR="value"
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "REAL_VAR");
    }

    #[test]
    fn test_quoted_braces_and_comments_in_function_body() {
        let uri = dummy_uri();
        let text = r#"
complex_fn() {
    echo "closing } inside quote"
    echo 'another } quote'
    # comment with } brace
    local inner_var="ok"
}
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let func = &symbols[0];
        assert_eq!(func.name, "complex_fn");
        assert_eq!(func.range.start.line, 1);
        assert_eq!(func.range.end.line, 6);
        let children = func.children.as_ref().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "inner_var");
    }

    #[test]
    fn test_deep_nesting_three_levels() {
        let uri = dummy_uri();
        let text = r#"
level1() {
    local v1=1
    level2() {
        local v2=2
        level3() {
            local v3=3
        }
    }
}
"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 1);
        let l1 = &symbols[0];
        assert_eq!(l1.name, "level1");
        let l1_children = l1.children.as_ref().unwrap();
        assert_eq!(l1_children.len(), 2); // v1, level2
        assert_eq!(l1_children[0].name, "v1");

        let l2 = &l1_children[1];
        assert_eq!(l2.name, "level2");
        let l2_children = l2.children.as_ref().unwrap();
        assert_eq!(l2_children.len(), 2); // v2, level3
        assert_eq!(l2_children[0].name, "v2");

        let l3 = &l2_children[1];
        assert_eq!(l3.name, "level3");
        let l3_children = l3.children.as_ref().unwrap();
        assert_eq!(l3_children.len(), 1);
        assert_eq!(l3_children[0].name, "v3");
    }

    #[test]
    fn test_array_and_indexed_assignments() {
        let uri = dummy_uri();
        let text = r#"
ARR=(1 2 3)
ARR+=(4 5)
MAP[key]=value
VAR+=suffix
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["ARR", "ARR", "MAP", "VAR"]);
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::VARIABLE);
        }
    }

    #[test]
    fn test_suffix_and_global_aliases() {
        let uri = dummy_uri();
        let text = r#"
alias -s txt=nvim
alias -g G='| grep'
alias -r locked='echo locked'
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["txt", "G", "locked"]);
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::OPERATOR);
        }
    }

    #[test]
    fn test_special_function_names() {
        let uri = dummy_uri();
        let text = r#"
my-kebab-func() { :; }
prompt_pure_setup() { :; }
ns::method() { :; }
my.func() { :; }
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "my-kebab-func",
                "prompt_pure_setup",
                "ns::method",
                "my.func"
            ]
        );
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::FUNCTION);
        }
    }

    #[test]
    fn test_multi_statement_single_line() {
        let uri = dummy_uri();
        let text = r#"a=1; b=2; fn() { c=3; }; d=4"#;
        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 4); // a, b, fn, d
        assert_eq!(symbols[0].name, "a");
        assert_eq!(symbols[0].kind, SymbolKind::VARIABLE);
        assert_eq!(symbols[1].name, "b");
        assert_eq!(symbols[1].kind, SymbolKind::VARIABLE);

        assert_eq!(symbols[2].name, "fn");
        assert_eq!(symbols[2].kind, SymbolKind::FUNCTION);
        let fn_children = symbols[2].children.as_ref().unwrap();
        assert_eq!(fn_children.len(), 1);
        assert_eq!(fn_children[0].name, "c");
        assert_eq!(fn_children[0].kind, SymbolKind::VARIABLE);

        assert_eq!(symbols[3].name, "d");
        assert_eq!(symbols[3].kind, SymbolKind::VARIABLE);
    }

    #[test]
    fn test_extract_symbols_ignores_heredoc_and_unbalanced_braces_in_heredoc() {
        let uri = dummy_uri();
        let text = concat!(
            "outer_fn() {\n",
            "    local before_heredoc=1\n",
            "    cat <<'EOF'\n",
            "}\n",
            "FAKE_IN_HEREDOC=99\n",
            "fake_heredoc_fn() { : }\n",
            "alias fake_alias='echo no'\n",
            "EOF\n",
            "    local after_heredoc=2\n",
            "}\n",
            "cat <<-END_DOC\n",
            "\tANOTHER_FAKE=3\n",
            "\tEND_DOC\n",
            "TOP_VAR=10\n",
        );

        let symbols = extract_document_symbols(text, &uri);
        assert_eq!(symbols.len(), 2); // outer_fn, TOP_VAR

        let outer = &symbols[0];
        assert_eq!(outer.name, "outer_fn");
        assert_eq!(outer.kind, SymbolKind::FUNCTION);
        assert_eq!(outer.range.start.line, 0);
        assert_eq!(outer.range.end.line, 9);

        let children = outer
            .children
            .as_ref()
            .expect("outer_fn should have children");
        let child_names: Vec<&str> = children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(child_names, vec!["before_heredoc", "after_heredoc"]);

        assert_eq!(symbols[1].name, "TOP_VAR");
        assert_eq!(symbols[1].kind, SymbolKind::VARIABLE);
    }

    #[test]
    fn test_extract_loop_and_read_variables() {
        let uri = dummy_uri();
        let text = r#"
for item in a b; do
    echo "$item"
done
select choice in x y; do
    break
done
for (( idx = 0; idx < 3; idx++ )); do
    echo "$idx"
done
while read -r line; do
    echo "$line"
done
"#;
        let symbols = extract_document_symbols(text, &uri);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["item", "choice", "idx", "line"]);
        for sym in &symbols {
            assert_eq!(sym.kind, SymbolKind::VARIABLE);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::{any_range, is_innermost_ge};
    use std::cmp::Ordering;

    #[kani::proof]
    fn kani_fast_compare_symbol_ranges_total_order_invariants() {
        let a = any_range();
        let b = any_range();
        let c = any_range();

        // 1. Reflexivity
        assert_eq!(compare_symbol_ranges(&a, &a), Ordering::Equal);

        // 2. Antisymmetry & identity of indiscernibles
        let ab = compare_symbol_ranges(&a, &b);
        let ba = compare_symbol_ranges(&b, &a);
        assert_eq!(ab, ba.reverse());
        assert_eq!(ab == Ordering::Equal, a == b);

        // 3. Transitivity (required by `slice::sort_by` total-order contract)
        let bc = compare_symbol_ranges(&b, &c);
        let ac = compare_symbol_ranges(&a, &c);
        if ab != Ordering::Greater && bc != Ordering::Greater {
            assert_ne!(ac, Ordering::Greater);
            if ab == Ordering::Less || bc == Ordering::Less {
                assert_eq!(ac, Ordering::Less);
            }
        }

        // 4. Nesting compatibility: strictly enclosing range sorts before nested range
        if range_contains(&a, &b) && a != b {
            assert_eq!(ab, Ordering::Less);
        }

        // 5. Exact duality with `is_innermost_ge`
        assert_eq!(ab != Ordering::Greater, is_innermost_ge(b, a));
    }
}
