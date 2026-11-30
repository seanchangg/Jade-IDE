//! Tree-sitter symbol outline for C++, Python, and Go (feature inventory §5.5).
//!
//! Replaces the Electron regex parser (`panels/structure-panel.ts`) with a real
//! parse: the same `tree-sitter-cpp` grammar already used by [`crate::highlight`]
//! drives a focused query ([`STRUCTURE_QUERY`]) that captures namespaces,
//! classes/structs, enums, free functions, and (inside a class/struct body)
//! methods + member variables. Nesting is recovered from the syntax tree (each
//! captured node's nearest captured ancestor is its parent), so the visual
//! "mermaid tree" treatment and the §4.7 tint hookup are preserved while the
//! brittle line-by-line regex logic is gone.
//!
//! Pure module: no GPUI. `parse_symbols` returns an owned [`Symbol`] tree with
//! 1-based `line`/`end_line` per symbol; the panel renders it and the code viewer
//! reads [`line_tint`] for the per-block background tint.

use tree_sitter::{Node, Query, QueryCursor, StreamingIterator};

use crate::theme::Theme;

/// Symbol classes shown in the outline (§5.5). Order/naming mirror the TS
/// `SymbolKind` union so the visual treatment maps 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Namespace,
    Class,
    Struct,
    Function,
    Method,
    Member,
    Enum,
}

/// C++ access level for a class/struct member (best-effort; the grammar exposes
/// `access_specifier` nodes so we track the section a member falls under).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Public,
    Private,
    Protected,
}

impl Access {
    pub fn label(self) -> &'static str {
        match self {
            Access::Public => "public",
            Access::Private => "private",
            Access::Protected => "protected",
        }
    }
}

/// One node in the outline tree. `line`/`end_line` are 1-based (matching the
/// editor gutter and the TS parser); `end_line == line` marks a single-line
/// symbol (no §4.7 tint). `access` is set only for class/struct members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub line: usize,
    pub end_line: usize,
    pub access: Option<Access>,
    pub children: Vec<Symbol>,
}

/// Number of colors in the §4.7 tint cycle (green/blue/amber/red/blue-gray),
/// resolved at paint time from [`Theme::series`] so the light theme gets its own
/// tints (the cycle *index* is what [`line_tint`] returns; the caller maps it
/// through `theme.series`).
pub const TINT_COUNT: usize = 5;

/// Kind → dot color (§5.5), resolved from the active [`Theme`]: class/function
/// periwinkle, struct accent (emerald), method amber, member muted, enum
/// blue-gray, namespace amber. Theme-aware so the light palette applies.
pub fn kind_color(kind: SymbolKind, theme: &Theme) -> u32 {
    match kind {
        SymbolKind::Class | SymbolKind::Function => theme.periwinkle,
        SymbolKind::Struct => theme.accent,
        SymbolKind::Method => theme.amber,
        SymbolKind::Member => theme.muted,
        SymbolKind::Enum => theme.blue_gray,
        SymbolKind::Namespace => theme.amber,
    }
}

/// The §4.7 background-tint **cycle index** for a 1-based source `line`, or `None`
/// if the line is not inside a top-level multi-line symbol. The index cycles over
/// the top-level multi-line symbols in document order (so adjacent blocks differ);
/// the caller maps it through `theme.series[idx]` at paint time.
pub fn line_tint(symbols: &[Symbol], line: usize) -> Option<usize> {
    let mut idx = 0usize;
    for s in symbols {
        if s.end_line > s.line {
            if line >= s.line && line <= s.end_line {
                return Some(idx % TINT_COUNT);
            }
            idx += 1;
        }
    }
    None
}

/// Total symbols in a tree (headless-smoke metric).
pub fn count(symbols: &[Symbol]) -> usize {
    symbols.iter().map(|s| 1 + count(&s.children)).sum()
}

/// The outline query. Each pattern captures a container node (`@def.<kind>`) and
/// its `@name`; nesting + method/function disambiguation happen in Rust from the
/// tree, so the patterns stay flat and robust. Function-like captures are all
/// `@def.func` and become `Method` only when their nearest captured ancestor is a
/// class/struct (else `Function`).
pub const STRUCTURE_QUERY: &str = r#"
; ── Namespaces ──
(namespace_definition name: (namespace_identifier) @name) @def.namespace

; ── Classes / structs / enums ──
(class_specifier name: (type_identifier) @name) @def.class
(struct_specifier name: (type_identifier) @name) @def.struct
(enum_specifier name: (type_identifier) @name) @def.enum

; ── Free functions & inline methods (definitions with a body) ──
(function_definition
  declarator: (function_declarator declarator: (identifier) @name)) @def.func
(function_definition
  declarator: (function_declarator declarator: (field_identifier) @name)) @def.func
(function_definition
  declarator: (function_declarator
    declarator: (qualified_identifier name: (identifier) @name))) @def.func
(function_definition
  declarator: (pointer_declarator
    declarator: (function_declarator declarator: (identifier) @name))) @def.func

; ── Method declarations (no body) inside a class/struct ──
(field_declaration
  declarator: (function_declarator declarator: (field_identifier) @name)) @def.func
(field_declaration
  declarator: (pointer_declarator
    declarator: (function_declarator declarator: (field_identifier) @name))) @def.func

; ── Constructors / destructors (declared, no body) ──
(declaration
  declarator: (function_declarator declarator: (identifier) @name)) @def.func
(declaration
  declarator: (function_declarator declarator: (destructor_name) @name)) @def.func

; ── Member variables ──
(field_declaration declarator: (field_identifier) @name) @def.member
(field_declaration
  declarator: (pointer_declarator declarator: (field_identifier) @name)) @def.member
"#;

/// Kind of a container node keyed by its `@def.<suffix>` capture name. `func` is
/// deferred (resolved to Method/Function by context).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RawKind {
    Namespace,
    Class,
    Struct,
    Enum,
    Func,
    /// A Go method: a top-level declaration with a receiver.
    Method,
    Member,
}

/// Flat parse entry, before nesting is applied.
struct Raw {
    name: String,
    raw_kind: RawKind,
    line: usize,
    end_line: usize,
    parent: Option<usize>,
    children: Vec<usize>,
}

/// The Python outline query (docs/python-mode.md). Same capture scheme as
/// [`STRUCTURE_QUERY`]: `@def.func` becomes `Method` under a class. A decorated
/// definition is captured at its `def`/`class` node, so the row reveals that
/// line and not the decorator. Members are the assignments directly in a class
/// body (`x = 1`, `x: int`); `self.x` assignments inside methods are not listed.
pub const PYTHON_STRUCTURE_QUERY: &str = r#"
(class_definition name: (identifier) @name) @def.class
(function_definition name: (identifier) @name) @def.func
(class_definition
  body: (block
    (expression_statement
      (assignment left: (identifier) @name) @def.member)))
"#;

/// The Go outline query (docs/go-mode.md). A `type_spec` is captured as a
/// class; [`parse_with`] makes it a struct when its type is a struct. A method
/// is a top-level declaration in Go, so it stays at the top level with its
/// receiver in the name (`Point.Norm`). A member is captured at its name, so
/// `X, Y float64` gives two rows. The pattern matches the fields of all struct
/// types. [`parse_with`] keeps only the fields of a named type
/// ([`go_named_field`]), and puts the fields of a nested anonymous struct below
/// their parent field ([`go_field_struct`]).
pub const GO_STRUCTURE_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @def.func
(method_declaration name: (field_identifier) @name) @def.method
(type_spec name: (type_identifier) @name) @def.class
(type_alias name: (type_identifier) @name) @def.class
(struct_type
  (field_declaration_list
    (field_declaration name: (field_identifier) @name @def.member)))
(interface_type (method_elem name: (field_identifier) @name) @def.func)
"#;

/// Which outline query (and grammar) a parse uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Cpp,
    Python,
    Go,
}

impl Lang {
    fn language(self) -> tree_sitter::Language {
        match self {
            Lang::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

/// The compiled outline query for `lang`, built once.
///
/// Compiling [`STRUCTURE_QUERY`] analyzes the whole C++ parse table — about
/// 45 ms, measured, against 10 ms to parse a 2,600-line header — so paying it
/// per call made every outline cost several frames before any parsing began.
fn structure_query(lang: Lang) -> Option<&'static Query> {
    static CPP: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    static PYTHON: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    static GO: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    let (cell, text) = match lang {
        Lang::Cpp => (&CPP, STRUCTURE_QUERY),
        Lang::Python => (&PYTHON, PYTHON_STRUCTURE_QUERY),
        Lang::Go => (&GO, GO_STRUCTURE_QUERY),
    };
    cell.get_or_init(|| Query::new(&lang.language(), text).ok())
        .as_ref()
}

/// Parse C++/Metal source into a nested outline. Returns an empty vec if the
/// grammar/query fails to load or the parse produces no symbols.
pub fn parse_symbols(source: &str) -> Vec<Symbol> {
    parse_with(Lang::Cpp, source)
}

/// Parse Python source into a nested outline: classes, functions, methods,
/// and class-body attributes. A class that derives from an `Enum`/`Flag` base
/// shows as an enum. `access` is always `None` (Python has no access levels).
pub fn parse_python_symbols(source: &str) -> Vec<Symbol> {
    parse_with(Lang::Python, source)
}

/// Parse Go source into an outline: types (with struct fields and interface
/// methods below them), functions, and methods. `access` is always `None`.
pub fn parse_go_symbols(source: &str) -> Vec<Symbol> {
    parse_with(Lang::Go, source)
}

/// The outline for a file, by its grammar ([`crate::highlight::grammar_for`]).
/// Empty for a language without an outline query (Verilog, plain text).
pub fn parse_symbols_for(path: &std::path::Path, source: &str) -> Vec<Symbol> {
    use crate::highlight::Grammar;
    match crate::highlight::grammar_for(path) {
        Some(Grammar::Cpp) => parse_symbols(source),
        Some(Grammar::Python) => parse_python_symbols(source),
        Some(Grammar::Go) => parse_go_symbols(source),
        Some(Grammar::Verilog) | None => Vec::new(),
    }
}

/// True if a Python `class_definition` lists an enum base (`Enum`, `IntEnum`,
/// `enum.Flag` …). Name-based: an alias or an indirect base is not seen.
fn is_python_enum(class: Node, src: &[u8]) -> bool {
    let Some(bases) = class.child_by_field_name("superclasses") else {
        return false;
    };
    let mut cursor = bases.walk();
    let found = bases.named_children(&mut cursor).any(|base| {
        let text = base.utf8_text(src).unwrap_or("");
        let last = text.rsplit('.').next().unwrap_or(text);
        matches!(last, "Enum" | "IntEnum" | "StrEnum" | "Flag" | "IntFlag")
    });
    found
}

/// The receiver type name of a Go `method_declaration` (`Point` for
/// `func (p *Point) Norm()`), without the pointer and the type arguments.
fn go_receiver(method: Node, src: &[u8]) -> Option<String> {
    fn first_type_name<'a>(node: Node<'a>) -> Option<Node<'a>> {
        if node.kind() == "type_identifier" {
            return Some(node);
        }
        let mut cursor = node.walk();
        let found = node.children(&mut cursor).find_map(first_type_name);
        found
    }
    let receiver = method.child_by_field_name("receiver")?;
    let name = first_type_name(receiver)?.utf8_text(src).ok()?;
    Some(name.to_string())
}

/// True if a Go `field_declaration` is a field of a named type. Its struct is
/// the type of a `type_spec`, or the type of a field of a named type. A field
/// of an anonymous struct in a function body or in a `var` declaration is not.
fn go_named_field(field: Node) -> bool {
    let mut field = field;
    loop {
        // field_declaration → field_declaration_list → struct_type → owner.
        let owner = field
            .parent()
            .and_then(|list| list.parent())
            .and_then(|strukt| strukt.parent());
        match owner {
            Some(o) if matches!(o.kind(), "type_spec" | "type_alias") => return true,
            Some(o) if o.kind() == "field_declaration" => field = o,
            _ => return false,
        }
    }
}

/// The anonymous struct type of the Go field `field` (`DB struct { Host
/// string }`), if `name` is the first name of the field. The fields of that
/// struct go below this name. A field with two names (`A, B struct {...}`)
/// puts them below the first name only.
fn go_field_struct<'a>(name: Node<'a>, field: Node<'a>) -> Option<Node<'a>> {
    let first = field.child_by_field_name("name")?;
    let ty = field.child_by_field_name("type")?;
    (first.id() == name.id() && ty.kind() == "struct_type").then_some(ty)
}

fn parse_with(lang: Lang, source: &str) -> Vec<Symbol> {
    let Some(query) = structure_query(lang) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang.language()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let src = source.as_bytes();

    // Which capture index carries `@name`; the container capture is any `@def.*`.
    let names = query.capture_names();

    // 1. Collect raw entries, deduped by container node id.
    let mut raws: Vec<Raw> = Vec::new();
    let mut id_to_idx: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut cursor = QueryCursor::new();
    let mut it = cursor.matches(query, tree.root_node(), src);
    while let Some(m) = it.next() {
        let mut container: Option<Node> = None;
        let mut raw_kind: Option<RawKind> = None;
        let mut name_node: Option<Node> = None;
        for cap in m.captures {
            let cap_name = names[cap.index as usize];
            if cap_name == "name" {
                name_node = Some(cap.node);
            } else if let Some(suffix) = cap_name.strip_prefix("def.") {
                container = Some(cap.node);
                raw_kind = Some(match suffix {
                    "namespace" => RawKind::Namespace,
                    "class" => RawKind::Class,
                    "struct" => RawKind::Struct,
                    "enum" => RawKind::Enum,
                    "member" => RawKind::Member,
                    "method" => RawKind::Method,
                    _ => RawKind::Func,
                });
            }
        }
        let (Some(node), Some(mut kind), Some(name_node)) = (container, raw_kind, name_node) else {
            continue;
        };
        if lang == Lang::Python && kind == RawKind::Class && is_python_enum(node, src) {
            kind = RawKind::Enum;
        }
        if lang == Lang::Go && kind == RawKind::Class {
            let spec_type = node.child_by_field_name("type");
            if spec_type.is_some_and(|t| t.kind() == "struct_type") {
                kind = RawKind::Struct;
            }
        }
        // A Go field gives a row only in a named type. When the field has an
        // anonymous struct type, the struct node also points to this row, so
        // `resolve_parents` puts the inner fields below the field. The name
        // node stays the container, so `X, Y float64` gives two rows.
        // A Go interface method gives a row only in a named interface type
        // (method_elem → interface_type → type_spec).
        if lang == Lang::Go && node.kind() == "method_elem" {
            let owner = node.parent().and_then(|interface| interface.parent());
            if !owner.is_some_and(|o| matches!(o.kind(), "type_spec" | "type_alias")) {
                continue;
            }
        }
        let mut body: Option<Node> = None;
        if lang == Lang::Go && kind == RawKind::Member {
            let Some(field) = node.parent() else {
                continue;
            };
            if !go_named_field(field) {
                continue;
            }
            body = go_field_struct(node, field);
        }
        if id_to_idx.contains_key(&node.id()) {
            continue;
        }
        let mut name = name_node.utf8_text(src).unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        if lang == Lang::Go && kind == RawKind::Method {
            if let Some(receiver) = go_receiver(node, src) {
                name = format!("{receiver}.{name}");
            }
        }
        id_to_idx.insert(node.id(), raws.len());
        if let Some(body) = body {
            id_to_idx.insert(body.id(), raws.len());
        }
        raws.push(Raw {
            name,
            raw_kind: kind,
            line: node.start_position().row + 1,
            end_line: body.unwrap_or(node).end_position().row + 1,
            parent: None,
            children: Vec::new(),
        });
    }

    // 2. Resolve each entry's parent = nearest captured ancestor in the tree.
    //    Walk the syntax tree once, keeping a stack of captured ancestors.
    resolve_parents(tree.root_node(), &id_to_idx, &mut raws, &mut Vec::new());

    // 3. Wire children (build() sorts them into document order by line).
    let parents: Vec<Option<usize>> = raws.iter().map(|r| r.parent).collect();
    for (i, p) in parents.iter().enumerate() {
        if let Some(pi) = p {
            raws[*pi].children.push(i);
        }
    }

    // 4. Build the owned Symbol tree from roots, resolving Func→Method/Function
    //    and member/method access from context.
    let roots: Vec<usize> = raws
        .iter()
        .enumerate()
        .filter(|(_, r)| r.parent.is_none())
        .map(|(i, _)| i)
        .collect();
    let mut out: Vec<Symbol> = roots
        .iter()
        .map(|&i| build(i, &raws, source, lang))
        .collect();
    out.sort_by_key(|s| s.line);
    out
}

/// Depth-first walk that assigns each captured node its nearest captured
/// ancestor. `stack` holds the raw indices of captured ancestors on the path.
fn resolve_parents(
    node: Node,
    id_to_idx: &std::collections::HashMap<usize, usize>,
    raws: &mut [Raw],
    stack: &mut Vec<usize>,
) {
    let mut pushed = false;
    if let Some(&idx) = id_to_idx.get(&node.id()) {
        if let Some(&parent_idx) = stack.last() {
            raws[idx].parent = Some(parent_idx);
        }
        stack.push(idx);
        pushed = true;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        resolve_parents(child, id_to_idx, raws, stack);
    }
    if pushed {
        stack.pop();
    }
}

/// Convert a raw entry (and its subtree) into an owned [`Symbol`], resolving the
/// final kind and access.
fn build(idx: usize, raws: &[Raw], source: &str, lang: Lang) -> Symbol {
    let r = &raws[idx];
    let parent_kind = r.parent.map(|p| raws[p].raw_kind);
    // A Python enum is a class, so its functions are methods. A C++ enum has
    // no captured children.
    let in_aggregate = match parent_kind {
        Some(RawKind::Class) | Some(RawKind::Struct) => true,
        Some(RawKind::Enum) => lang == Lang::Python,
        _ => false,
    };

    let kind = match r.raw_kind {
        RawKind::Namespace => SymbolKind::Namespace,
        RawKind::Class => SymbolKind::Class,
        RawKind::Struct => SymbolKind::Struct,
        RawKind::Enum => SymbolKind::Enum,
        RawKind::Member => SymbolKind::Member,
        RawKind::Func => {
            if in_aggregate {
                SymbolKind::Method
            } else {
                SymbolKind::Function
            }
        }
        RawKind::Method => SymbolKind::Method,
    };

    // Access only meaningful for members/methods of a C++ class/struct.
    let access = if lang == Lang::Cpp
        && in_aggregate
        && matches!(kind, SymbolKind::Method | SymbolKind::Member)
    {
        let parent_line = r.parent.map(|p| raws[p].line).unwrap_or(0);
        Some(access_at(r.line, parent_line, source, parent_kind))
    } else {
        None
    };

    let mut children: Vec<Symbol> = raws[idx]
        .children
        .iter()
        .map(|&c| build(c, raws, source, lang))
        .collect();
    children.sort_by_key(|s| s.line);

    Symbol {
        name: r.name.clone(),
        kind,
        line: r.line,
        end_line: r.end_line,
        access,
        children,
    }
}

/// Best-effort access level for a member on 1-based `member_line`, given the
/// enclosing aggregate's opening line `parent_line` and kind. Scans
/// `access_specifier` lines **inside that aggregate** (between `parent_line` and
/// the member); defaults to `private` for a class and `public` for a struct.
fn access_at(
    member_line: usize,
    parent_line: usize,
    source: &str,
    parent_kind: Option<RawKind>,
) -> Access {
    let mut access = if matches!(parent_kind, Some(RawKind::Struct)) {
        Access::Public
    } else {
        Access::Private
    };
    for (i, raw) in source.lines().enumerate() {
        let line = i + 1;
        if line <= parent_line {
            continue;
        }
        if line >= member_line {
            break;
        }
        let t = raw.trim_start();
        if t.starts_with("public:") {
            access = Access::Public;
        } else if t.starts_with("private:") {
            access = Access::Private;
        } else if t.starts_with("protected:") {
            access = Access::Protected;
        }
    }
    access
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
namespace app {

class Widget {
public:
    Widget();
    ~Widget();
    int area() const;
    void resize(int w, int h);
private:
    int width_;
    float* data_;
};

struct Point {
    int x;
    int y;
};

enum class Color { Red, Green, Blue };

} // namespace app

int add(int a, int b) {
    return a + b;
}
"#;

    fn find<'a>(syms: &'a [Symbol], name: &str) -> Option<&'a Symbol> {
        for s in syms {
            if s.name == name {
                return Some(s);
            }
            if let Some(f) = find(&s.children, name) {
                return Some(f);
            }
        }
        None
    }

    #[test]
    fn query_compiles() {
        let language = tree_sitter_cpp::LANGUAGE;
        assert!(Query::new(&language.into(), STRUCTURE_QUERY).is_ok());
    }

    #[test]
    fn extracts_namespace_class_struct_enum_and_free_function() {
        let syms = parse_symbols(FIXTURE);

        // Top-level: namespace app + free function add.
        let ns = find(&syms, "app").expect("namespace");
        assert_eq!(ns.kind, SymbolKind::Namespace);
        let add = find(&syms, "add").expect("free function");
        assert_eq!(add.kind, SymbolKind::Function);

        // Class/struct/enum are nested under the namespace.
        let widget = find(&ns.children, "Widget").expect("class");
        assert_eq!(widget.kind, SymbolKind::Class);
        let point = find(&ns.children, "Point").expect("struct");
        assert_eq!(point.kind, SymbolKind::Struct);
        let color = find(&ns.children, "Color").expect("enum");
        assert_eq!(color.kind, SymbolKind::Enum);
    }

    #[test]
    fn class_methods_and_members_nest_with_kinds() {
        let syms = parse_symbols(FIXTURE);
        let widget = find(&syms, "Widget").expect("class");

        let area = find(&widget.children, "area").expect("method");
        assert_eq!(area.kind, SymbolKind::Method);
        let resize = find(&widget.children, "resize").expect("method");
        assert_eq!(resize.kind, SymbolKind::Method);
        let ctor = find(&widget.children, "Widget").expect("constructor");
        assert_eq!(ctor.kind, SymbolKind::Method);

        let width = find(&widget.children, "width_").expect("member");
        assert_eq!(width.kind, SymbolKind::Member);
        let data = find(&widget.children, "data_").expect("pointer member");
        assert_eq!(data.kind, SymbolKind::Member);
    }

    #[test]
    fn access_specifiers_detected() {
        let syms = parse_symbols(FIXTURE);
        let widget = find(&syms, "Widget").expect("class");
        let area = find(&widget.children, "area").expect("method");
        assert_eq!(area.access, Some(Access::Public));
        let width = find(&widget.children, "width_").expect("member");
        assert_eq!(width.access, Some(Access::Private));
        // Struct members default to public.
        let point = find(&syms, "Point").expect("struct");
        let x = find(&point.children, "x").expect("member x");
        assert_eq!(x.access, Some(Access::Public));
    }

    #[test]
    fn line_numbers_are_one_based_and_span_blocks() {
        let syms = parse_symbols(FIXTURE);
        // `int add(int a, int b) {` is on line 24 in the fixture (leading newline
        // makes line 1 empty).
        let add = find(&syms, "add").expect("add");
        let text_line = FIXTURE.lines().nth(add.line - 1).unwrap();
        assert!(
            text_line.contains("int add"),
            "line {} = {:?}",
            add.line,
            text_line
        );
        assert!(add.end_line > add.line, "multi-line function spans lines");

        // Widget class spans from its `class Widget {` line to its `};`.
        let widget = find(&syms, "Widget").unwrap();
        assert!(widget.end_line > widget.line);
    }

    #[test]
    fn tints_cycle_over_top_level_multiline_symbols() {
        // Two adjacent top-level multi-line functions get different tints.
        let src = "int a() {\n  return 1;\n}\nint b() {\n  return 2;\n}\n";
        let syms = parse_symbols(src);
        assert_eq!(syms.len(), 2);
        let t_a = line_tint(&syms, 1).expect("a tint");
        let t_b = line_tint(&syms, 4).expect("b tint");
        assert_eq!(t_a, 0);
        assert_eq!(t_b, 1);
        assert_ne!(t_a, t_b);
        // A line outside any symbol has no tint.
        assert_eq!(line_tint(&syms, 3), Some(0)); // still inside a()'s block
        assert_eq!(line_tint(&syms, 99), None);
    }

    const PY_FIXTURE: &str = r#"
import enum
from dataclasses import dataclass

LIMIT = 3

class Color(enum.Enum):
    RED = 1
    GREEN = 2

    def label(self):
        return self.name

@dataclass
class Point:
    x: int
    y: int = 0

    @property
    def norm(self):
        return 1

    async def load(self):
        def inner():
            pass
        self.z = 1

def main():
    pass
"#;

    #[test]
    fn python_query_compiles() {
        let language = tree_sitter_python::LANGUAGE;
        assert!(Query::new(&language.into(), PYTHON_STRUCTURE_QUERY).is_ok());
    }

    #[test]
    fn python_classes_functions_methods_and_members() {
        let syms = parse_python_symbols(PY_FIXTURE);
        // Module-level assignments (`LIMIT`) are not symbols.
        let top: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(top, vec!["Color", "Point", "main"]);

        let color = &syms[0];
        assert_eq!(color.kind, SymbolKind::Enum);
        assert_eq!(find(&color.children, "RED").unwrap().kind, SymbolKind::Member);
        assert_eq!(find(&color.children, "label").unwrap().kind, SymbolKind::Method);

        let point = &syms[1];
        assert_eq!(point.kind, SymbolKind::Class);
        // The decorated class starts on its `class` line.
        assert!(PY_FIXTURE.lines().nth(point.line - 1).unwrap().starts_with("class Point"));
        let x = find(&point.children, "x").expect("annotated attribute");
        assert_eq!(x.kind, SymbolKind::Member);
        assert_eq!(x.access, None);
        assert_eq!(find(&point.children, "y").unwrap().kind, SymbolKind::Member);
        assert_eq!(find(&point.children, "norm").unwrap().kind, SymbolKind::Method);
        // `self.z = 1` is not a member.
        assert!(find(&point.children, "z").is_none());

        // A nested def sits under its method, as a function.
        let load = find(&point.children, "load").expect("async method");
        assert_eq!(load.kind, SymbolKind::Method);
        assert_eq!(find(&load.children, "inner").unwrap().kind, SymbolKind::Function);

        assert_eq!(syms[2].kind, SymbolKind::Function);
        assert_eq!(count(&syms), 11);
    }

    const GO_FIXTURE: &str = r#"
package geo

const Limit = 3

type Point struct {
	X, Y float64
	name string
}

type Shape interface {
	Area() float64
}

type Celsius float64

func (p *Point) Norm() float64 {
	return p.X
}

func (c Celsius) String() string { return "" }

func main() {
	f := func() {}
	f()
}
"#;

    #[test]
    fn go_query_compiles() {
        let language = tree_sitter_go::LANGUAGE;
        assert!(Query::new(&language.into(), GO_STRUCTURE_QUERY).is_ok());
    }

    #[test]
    fn go_types_functions_methods_and_members() {
        let syms = parse_go_symbols(GO_FIXTURE);
        let top: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            top,
            vec!["Point", "Shape", "Celsius", "Point.Norm", "Celsius.String", "main"]
        );

        let point = &syms[0];
        assert_eq!(point.kind, SymbolKind::Struct);
        let fields: Vec<&str> = point.children.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(fields, vec!["X", "Y", "name"]);
        assert!(point.children.iter().all(|s| s.kind == SymbolKind::Member));

        let shape = &syms[1];
        assert_eq!(shape.kind, SymbolKind::Class);
        assert_eq!(find(&shape.children, "Area").unwrap().kind, SymbolKind::Method);

        assert_eq!(syms[2].kind, SymbolKind::Class);
        assert_eq!(syms[3].kind, SymbolKind::Method);
        assert!(GO_FIXTURE.lines().nth(syms[3].line - 1).unwrap().starts_with("func (p *Point)"));
        assert_eq!(syms[4].kind, SymbolKind::Method);
        assert_eq!(syms[5].kind, SymbolKind::Function);
        assert_eq!(count(&syms), 10);
        assert!(parse_go_symbols("").is_empty());
    }

    const GO_FIELDS_FIXTURE: &str = r#"
package conf

type Config struct {
	Name string
	DB   struct {
		Host string
		Port int
	}
	X, Y float64
}

var cfg struct {
	Debug bool
}

func TestAdd(t *testing.T) {
	tests := []struct {
		name string
		want int
	}{
		{"one", 1},
	}
	_ = tests
}
"#;

    #[test]
    fn go_members_come_only_from_named_types() {
        // An anonymous interface gives no rows.
        assert!(parse_go_symbols("package p\n\nvar x interface {\n\tM()\n}\n").is_empty());
        let syms = parse_go_symbols(GO_FIELDS_FIXTURE);
        // `var cfg struct {...}` gives no rows.
        let top: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(top, vec!["Config", "TestAdd"]);

        let config = &syms[0];
        assert_eq!(config.kind, SymbolKind::Struct);
        let fields: Vec<&str> = config.children.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(fields, vec!["Name", "DB", "X", "Y"]);
        assert!(config.children.iter().all(|s| s.kind == SymbolKind::Member));

        // The fields of the anonymous struct go below `DB`, not next to it.
        let db = &config.children[1];
        let inner: Vec<&str> = db.children.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(inner, vec!["Host", "Port"]);
        assert!(db.children.iter().all(|s| s.kind == SymbolKind::Member));
        assert!(db.end_line > db.line);
        // `X, Y float64` gives two rows, and each row has no children.
        assert!(config.children[2].children.is_empty());
        assert!(config.children[3].children.is_empty());

        // The table of a table-driven test gives no rows below the function.
        let test = &syms[1];
        assert_eq!(test.kind, SymbolKind::Function);
        assert!(test.children.is_empty());
        assert_eq!(count(&syms), 8);
    }

    #[test]
    fn go_two_names_with_one_struct_type_nest_below_the_first_name() {
        let src = "package p\n\ntype T struct {\n\tA, B struct {\n\t\tC int\n\t}\n}\n";
        let syms = parse_go_symbols(src);
        assert_eq!(syms.len(), 1);
        let fields: Vec<&str> = syms[0].children.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(fields, vec!["A", "B"]);
        assert_eq!(find(&syms[0].children[0].children, "C").unwrap().kind, SymbolKind::Member);
        assert!(syms[0].children[1].children.is_empty());
    }

    #[test]
    fn parse_symbols_for_picks_the_grammar_by_path() {
        use std::path::Path;
        let py = parse_symbols_for(Path::new("train.py"), "def f():\n    pass\n");
        assert_eq!(py.len(), 1);
        let cpp = parse_symbols_for(Path::new("a.cpp"), "int f() {\n  return 1;\n}\n");
        assert_eq!(cpp.len(), 1);
        let go = parse_symbols_for(Path::new("main.go"), "package main\n\nfunc main() {\n}\n");
        assert_eq!(go.len(), 1);
        assert!(parse_symbols_for(Path::new("blink.v"), "module m; endmodule\n").is_empty());
        assert!(parse_python_symbols("").is_empty());
    }

    #[test]
    fn empty_and_plain_sources_are_safe() {
        assert!(parse_symbols("").is_empty());
        assert!(parse_symbols("// just a comment\n").is_empty());
        // app, Widget, ctor, dtor, area, resize, width_, data_, Point, x, y,
        // Color, add.
        assert_eq!(count(&parse_symbols(FIXTURE)), 13);
    }
}
