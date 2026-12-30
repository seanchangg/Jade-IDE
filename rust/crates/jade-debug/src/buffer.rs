//! Finds the memory of a buffer or a matrix in the text of lldb.
//!
//! The driver dumps the expression one level deep with the flags of
//! [`dump_flags`]. The dump has the type, the value, and the address of the
//! object and of each member:
//!
//! ```text
//! 0x0000000100008018: (float[3][4]) M = {
//! 0x0000000100008018:   (float[4]) [0] = {...}
//! 0x0000000100008028:   (float[4]) [1] = {...}
//! ```
//!
//! [`classify`] then gives the kind of the object. The functions here have no
//! I/O.

use std::sync::LazyLock;

use regex::Regex;

/// The prefix of a dump line: an address, a register name, or no text.
static LOCATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:([^\s():]*):)?( *)\(").unwrap());

/// A path that `frame variable` can read without the expression parser.
static PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[*&]*(?:::)?[A-Za-z_]\w*(?:(?:\.|->|::)[A-Za-z_]\w*|\[\d+\])*$").unwrap()
});

/// A `std::vector` or its base class, but not `std::vector<bool>`: its elements
/// are bits.
static VECTOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^std::(?:__\w+::)?(?:vector|__vector_\w+)<(?:[^b]|b[^o]|bo[^o])").unwrap()
});

/// Words that can be before or after a type and do not change it here.
const QUALIFIERS: [&str; 9] = [
    "const",
    "volatile",
    "restrict",
    "__restrict",
    "_Nonnull",
    "_Nullable",
    "_Null_unspecified",
    "__strong",
    "__unsafe_unretained",
];

/// The flags of the `frame variable` and `expression` commands: static types,
/// no summaries and no formatters, with types and addresses. The raw flag `-R`
/// is not a good alternative: it removes the limit on the number of elements.
pub(crate) fn dump_flags(depth: u32) -> String {
    format!("-d no-dynamic-values -S false -Y -T -L -D {depth}")
}

pub(crate) fn is_variable_path(expr: &str) -> bool {
    PATH_RE.is_match(expr)
}

/// One line of a dump.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Node {
    /// The address of the object. `None` when it is in a register.
    pub(crate) location: Option<u64>,
    pub(crate) type_: String,
    pub(crate) name: String,
    pub(crate) value: String,
}

impl Node {
    /// The value as an address: a pointer, or the target of a reference.
    fn pointer(&self) -> Option<u64> {
        if self.value.starts_with("NULL") || self.value.starts_with("nullptr") {
            return Some(0);
        }
        leading_hex(&self.value)
    }
}

/// The object and its members at all depths, in the order of the text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Dump {
    pub(crate) root: Node,
    pub(crate) members: Vec<Node>,
}

impl Dump {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut nodes = text.lines().filter_map(parse_node);
        let root = nodes.next()?;
        Some(Dump {
            root,
            members: nodes.collect(),
        })
    }

    fn member(&self, name: &str) -> Option<&Node> {
        self.members.iter().find(|node| node.name == name)
    }
}

/// What the dump shows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    Pointer {
        address: u64,
        elem: Option<String>,
    },
    /// A `T[N][M]` or a `std::array<T, N>`.
    Array {
        address: Option<u64>,
        elem: String,
        extents: Vec<u64>,
        /// The size of one element of the outermost extent.
        stride: Option<u64>,
    },
    /// A name for an array type (`typedef float Row[4]`): the type text does
    /// not have the outermost extent.
    NamedArray {
        address: Option<u64>,
        elem: String,
        inner: Vec<u64>,
        stride: Option<u64>,
    },
    /// A name for a pointer type: the type text does not have the element type.
    NamedPointer {
        address: u64,
    },
    Vector {
        begin: u64,
        end: u64,
        elem: Option<String>,
    },
    /// A `std::vector` with a layout that this depth does not show.
    HiddenVector {
        elem: Option<String>,
    },
    /// A `MTL::Buffer *` or an `id<MTLBuffer>`.
    Metal {
        object: u64,
    },
    Other,
}

pub(crate) fn classify(dump: &Dump) -> Kind {
    let root = &dump.root;
    let (type_, is_reference) = without_reference(&root.type_);
    let type_ = type_.as_str();

    if type_.starts_with("id<") && type_.contains("MTLBuffer") {
        return match root.pointer() {
            Some(object) => Kind::Metal { object },
            None => Kind::Other,
        };
    }

    if let Some(elem) = pointee(type_) {
        // A reference has the address of the pointer. The pointer is the member.
        let node = if is_reference {
            dump.members.first()
        } else {
            Some(root)
        };
        return match node.and_then(Node::pointer) {
            Some(object) if elem == "MTL::Buffer" => Kind::Metal { object },
            Some(address) => Kind::Pointer {
                address,
                elem: (elem != "void").then_some(elem),
            },
            None => Kind::Other,
        };
    }

    let address = if is_reference {
        root.pointer()
    } else {
        root.location
    };
    if let Some((elem, extents)) = array_type(type_) {
        return Kind::Array {
            address,
            elem,
            extents,
            stride: stride(dump),
        };
    }

    if let Some(kind) = vector(dump, type_) {
        return kind;
    }

    if let Some((elem, extents)) = dump
        .member("__elems_")
        .and_then(|node| array_type(&node.type_))
    {
        return Kind::Array {
            address,
            elem,
            extents,
            stride: None,
        };
    }

    if let Some(first) = dump.member("[0]") {
        let (elem, inner) =
            array_type(&first.type_).unwrap_or_else(|| (clean_type(&first.type_), Vec::new()));
        return Kind::NamedArray {
            address,
            elem,
            inner,
            stride: stride(dump),
        };
    }

    match root.pointer() {
        // `int (*)(float)` is the address of code.
        Some(address) if !is_reference && dump.members.is_empty() && !type_.ends_with(')') => {
            Kind::NamedPointer { address }
        }
        _ => Kind::Other,
    }
}

fn vector(dump: &Dump, type_: &str) -> Option<Kind> {
    // The types of the members show a `std::vector` behind a type name.
    let is_vector = |text: &str| VECTOR_RE.is_match(text);
    let begin = dump.member("__begin_");
    let shows_vector = is_vector(type_) && type_.ends_with('>')
        || begin.is_some_and(|node| is_vector(&node.type_))
        || dump
            .members
            .first()
            .is_some_and(|node| node.type_.contains("::__vector_") && is_vector(&node.type_));
    if !shows_vector {
        return None;
    }
    let elem = begin
        .and_then(|node| first_argument(&node.type_).or_else(|| pointee(&node.type_)))
        .or_else(|| first_argument(type_))
        .or_else(|| first_argument(&dump.members.first()?.type_));
    let bounds = begin
        .and_then(Node::pointer)
        .zip(dump.member("__end_").and_then(Node::pointer));
    Some(match bounds {
        Some((begin, end)) => Kind::Vector { begin, end, elem },
        None => Kind::HiddenVector { elem },
    })
}

/// The distance between the first two elements of an array.
fn stride(dump: &Dump) -> Option<u64> {
    let first = dump.member("[0]")?.location?;
    dump.member("[1]")?.location?.checked_sub(first)
}

/// Parse `0x…:   (type) name = value`. A line without a type is not a node.
fn parse_node(line: &str) -> Option<Node> {
    let found = LOCATION_RE.captures(line)?;
    let location = found.get(1).and_then(|text| leading_hex(text.as_str()));
    let rest = &line[found.get(0)?.end()..];
    let (type_, rest) = rest.split_at(closing(rest, '(', ')')?);
    let rest = rest[1..].strip_prefix(' ')?;
    // lldb prints ` ={...}` for a member below the depth limit.
    let (name, value) = rest.split_once(" =")?;
    Some(Node {
        location,
        type_: type_.trim().to_string(),
        name: name.to_string(),
        value: value.trim().to_string(),
    })
}

/// The index of the bracket that closes the one before `text`.
fn closing(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 1;
    text.char_indices().find_map(|(at, c)| {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
        }
        (depth == 0).then_some(at)
    })
}

fn leading_hex(text: &str) -> Option<u64> {
    let digits = text.strip_prefix("0x")?;
    let end = digits
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(digits.len());
    u64::from_str_radix(&digits[..end], 16).ok()
}

/// Remove the qualifiers at the start and at the end of a type.
fn clean_type(type_: &str) -> String {
    let mut text = type_.trim();
    loop {
        let shorter = QUALIFIERS.iter().find_map(|word| {
            let start = text.strip_prefix(word).filter(|rest| rest.starts_with(' '));
            // `float *const` has no space before the qualifier.
            let end = text
                .strip_suffix(word)
                .filter(|rest| rest.ends_with([' ', '*', ']']));
            start.or(end)
        });
        match shorter {
            Some(rest) => text = rest.trim(),
            None => return text.to_string(),
        }
    }
}

/// Remove the reference from a type: `T &`, `T &&`, `float (&)[3]`.
fn without_reference(type_: &str) -> (String, bool) {
    let text = clean_type(type_);
    for mark in ["(&&)", "(&)"] {
        if let Some((before, after)) = text.split_once(mark) {
            return (format!("{}{after}", before.trim_end()), true);
        }
    }
    let stripped = text.trim_end_matches('&');
    (clean_type(stripped), stripped.len() < text.len())
}

/// The type behind a pointer: `float` for `const float *` and `float (*)[4]`.
fn pointee(type_: &str) -> Option<String> {
    let text = clean_type(type_);
    let mut base = text.as_str();
    while let Some(open) = base.strip_suffix(']').and_then(|rest| rest.rfind('[')) {
        base = base[..open].trim_end();
    }
    if let Some(elem) = base.strip_suffix("(*)") {
        return (base.len() < text.len()).then(|| clean_type(elem));
    }
    text.strip_suffix('*').map(clean_type)
}

/// The element type and the extents of `float[3][4]`.
fn array_type(type_: &str) -> Option<(String, Vec<u64>)> {
    let text = clean_type(type_);
    let mut base = text.as_str();
    let mut extents = Vec::new();
    while let Some(open) = base.strip_suffix(']').and_then(|rest| rest.rfind('[')) {
        // `float[]` has no known extent.
        extents.extend(base[open + 1..base.len() - 1].parse::<u64>());
        base = base[..open].trim_end();
    }
    if base.len() == text.len() || base.ends_with(')') && base.contains('*') {
        return None;
    }
    extents.reverse();
    Some((clean_type(base), extents))
}

/// The first template argument: `float` for `std::vector<float, A>::pointer`.
fn first_argument(type_: &str) -> Option<String> {
    let start = type_.find('<')? + 1;
    let arguments = &type_[start..];
    let arguments = &arguments[..closing(arguments, '<', '>')?];
    let mut depth = 0;
    let end = arguments.find(|c: char| {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            _ => {}
        }
        c == ',' && depth == 0
    });
    Some(clean_type(&arguments[..end.unwrap_or(arguments.len())]))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real text of lldb-1703 from `target variable` and `expression` on static
    // programs, with the flags of `dump_flags(1)`.

    const ARRAY: &str = "\
0x0000000100008018: (float[3][4]) M = {
0x0000000100008018:   (float[4]) [0] = (1, 2, 3, 4){...}
0x0000000100008028:   (float[4]) [1] = (5, 6, 7, 8){...}
0x0000000100008038:   (float[4]) [2] = (0, 0, 0, 0){...}
}
";
    const ARRAY_REFERENCE: &str = "\
0x0000000100004060: (float (&)[3][4]) MREF = 0x0000000100008018: {
0x0000000100008018:   (float[4]) [0] = (1, 2, 3, 4){...}
0x0000000100008028:   (float[4]) [1] = (5, 6, 7, 8){...}
0x0000000100008038:   (float[4]) [2] = (0, 0, 0, 0){...}
}
";
    const POINTER_REFERENCE: &str = "\
0x0000000100004058: (float *&) PREF = 0x0000000100008060: {
0x0000000100008060:   (float *) &::PREF = 0x0000000100008028{...}
}
";
    const NAMED_ARRAY: &str = "\
0x0000000100008098: (Row) R = {
0x0000000100008098:   (float) [0] = 9
0x000000010000809c:   (float) [1] = 8
0x00000001000080a0:   (float) [2] = 7
0x00000001000080a4:   (float) [3] = 6
}
";
    const STD_ARRAY: &str = "\
0x0000000100008068: (std::array<std::array<float, 4>, 3>) s.aa = {
0x0000000100008068:   (std::array<float, 4>[3]) __elems_ ={...}
}
";
    const VECTOR: &str = "\
0x00000001000514b8: (std::vector<char>) matref.matrix = {
0x00000001000514b8:   (std::vector<char>::pointer) __begin_ = 0x00000001000080c8 \"\\U00000001\"{...}
0x00000001000514c0:   (std::vector<char>::pointer) __end_ = 0x00000001000480c8 \"\"{...}
0x00000001000514c8:   (std::vector<char>::(anonymous struct))  ={...}
}
";
    const NAMED_VECTOR_REFERENCE: &str = "\
0x0000000100004050: (VF &) vfref = 0x00000001000514d0: {
0x00000001000514d0:   (std::vector<float>::pointer) __begin_ = 0x0000000100008018{...}
0x00000001000514d8:   (std::vector<float>::pointer) __end_ = 0x0000000100008048{...}
0x00000001000514e0:   (std::vector<float>::(anonymous struct))  ={...}
}
";
    const EMPTY_VECTOR: &str = "\
0x0000000100008050: (std::vector<std::vector<float> >) s.vv = {
0x0000000100008050:   (std::vector<std::vector<float> >::pointer) __begin_ = NULL{...}
0x0000000100008058:   (std::vector<std::vector<float> >::pointer) __end_ = NULL{...}
0x0000000100008060:   (std::vector<std::vector<float> >::(anonymous struct))  ={...}
}
";
    const OLD_VECTOR: &str = "\
0x0000000100008018: (std::vector<float>) ov = {
0x0000000100008018:   (std::__vector_base<float>) std::__1::__vector_base<float, std::__1::allocator<float> > ={...}
}
";
    const OLD_VECTOR_DEEP: &str = "\
0x0000000100008018: (std::vector<float>) ov = {
0x0000000100008018:   (std::__vector_base<float>) std::__1::__vector_base<float, std::__1::allocator<float> > = {
0x0000000100008018:     (float *) __begin_ = 0x0000000100008000
0x0000000100008020:     (float *) __end_ = 0x0000000100008018
0x0000000100008028:     (std::__compressed_pair<float *, std::allocator<float> >) __end_cap_ = {
0x0000000100008028:       (float *) __value_ = 0x0000000100008018{...}
    }
  }
}
";
    const BOOL_VECTOR: &str = "\
0x00000001000515d0: (std::vector<bool>) vb = {
0x00000001000515d0:   (std::vector<bool>::__storage_pointer) __begin_ = 0x0000000000000000{...}
0x00000001000515d8:   (std::vector<bool>::size_type) __size_ = 0
0x00000001000515e0:   (std::vector<bool>::(anonymous struct))  ={...}
}
";
    const STRUCT: &str = "\
0x0000000100004048: (Matrix &) matref = 0x00000001000514a8: {
0x00000001000514a8:   (uint32_t) rows = 2
0x00000001000514ac:   (uint32_t) cols = 3
0x00000001000514b0:   (size_t) elem_size = 4
0x00000001000514b8:   (std::vector<char>) matrix = size=262144{...}
}
";

    fn kind(text: &str) -> Kind {
        classify(&Dump::parse(text).expect("the text has a value"))
    }

    fn pointer(address: u64, elem: &str) -> Kind {
        Kind::Pointer {
            address,
            elem: Some(elem.to_string()),
        }
    }

    #[test]
    fn a_dump_has_the_address_and_the_type_of_each_member() {
        let dump = Dump::parse(ARRAY).unwrap();
        assert_eq!(dump.root.location, Some(0x1_0000_8018));
        assert_eq!(dump.root.type_, "float[3][4]");
        assert_eq!(dump.root.name, "M");
        assert_eq!(dump.members.len(), 3);
        assert_eq!(dump.members[1].name, "[1]");
        assert_eq!(dump.members[1].location, Some(0x1_0000_8028));
    }

    #[test]
    fn text_without_a_value_is_not_a_dump() {
        assert_eq!(
            Dump::parse("error: Command requires a current process.\n"),
            None
        );
        assert_eq!(Dump::parse("   ^\n   error: expected ']'\n"), None);
        assert_eq!(Dump::parse(""), None);
    }

    #[test]
    fn pointers() {
        assert_eq!(
            kind("0x0000000100008060: (float *) P = 0x0000000100008028"),
            pointer(0x1_0000_8028, "float")
        );
        assert_eq!(
            kind("0x0000000100008068: (const uint32_t *) CP = 0x000000010000804c"),
            pointer(0x1_0000_804c, "uint32_t")
        );
        assert_eq!(
            kind("0x0000000100008078: (float (*)[4]) PA = 0x0000000100008018"),
            pointer(0x1_0000_8018, "float")
        );
        assert_eq!(
            kind("0x0000000100008090: (float **) PP = 0x0000000100008080"),
            pointer(0x1_0000_8080, "float *")
        );
        // In a register, and with a qualifier after the star.
        assert_eq!(
            kind("x19: (float *const __restrict) p = 0x0000000100008080"),
            pointer(0x1_0000_8080, "float")
        );
        assert_eq!(
            kind("scalar: (float (*)[3][4]) &M = 0x0000000100008018"),
            pointer(0x1_0000_8018, "float")
        );
        assert_eq!(kind(POINTER_REFERENCE), pointer(0x1_0000_8028, "float"));
        assert_eq!(
            kind("0x0000000100008070: (void *) V = 0x0000000100008048"),
            Kind::Pointer {
                address: 0x1_0000_8048,
                elem: None
            }
        );
        assert_eq!(
            kind("0x0000000863715290: (FP) $10 = 0x0000000100008038"),
            Kind::NamedPointer {
                address: 0x1_0000_8038
            }
        );
    }

    #[test]
    fn metal_buffers() {
        let metal = Kind::Metal {
            object: 0x6000_02f3_c000,
        };
        assert_eq!(
            kind("0x000000016fdfe7d8: (MTL::Buffer *) buf = 0x0000600002f3c000"),
            metal
        );
        assert_eq!(
            kind("0x000000016fdfe7d8: (id<MTLBuffer>) buf = 0x0000600002f3c000"),
            metal
        );
    }

    #[test]
    fn arrays() {
        let matrix = Kind::Array {
            address: Some(0x1_0000_8018),
            elem: "float".to_string(),
            extents: vec![3, 4],
            stride: Some(16),
        };
        assert_eq!(kind(ARRAY), matrix);
        assert_eq!(kind(ARRAY_REFERENCE), matrix);
        assert_eq!(
            kind("0x0000000100008080: (float *[2]) PARR = {"),
            Kind::Array {
                address: Some(0x1_0000_8080),
                elem: "float *".to_string(),
                extents: vec![2],
                stride: None,
            }
        );
        assert_eq!(
            kind(STD_ARRAY),
            Kind::Array {
                address: Some(0x1_0000_8068),
                elem: "std::array<float, 4>".to_string(),
                extents: vec![3],
                stride: None,
            }
        );
        assert_eq!(
            kind(NAMED_ARRAY),
            Kind::NamedArray {
                address: Some(0x1_0000_8098),
                elem: "float".to_string(),
                inner: vec![],
                stride: Some(4),
            }
        );
    }

    #[test]
    fn vectors() {
        assert_eq!(
            kind(VECTOR),
            Kind::Vector {
                begin: 0x1_0000_80c8,
                end: 0x1_0004_80c8,
                elem: Some("char".to_string()),
            }
        );
        assert_eq!(
            kind(NAMED_VECTOR_REFERENCE),
            Kind::Vector {
                begin: 0x1_0000_8018,
                end: 0x1_0000_8048,
                elem: Some("float".to_string()),
            }
        );
        assert_eq!(
            kind(EMPTY_VECTOR),
            Kind::Vector {
                begin: 0,
                end: 0,
                elem: Some("std::vector<float>".to_string()),
            }
        );
        // The form of the raw flag `-R`.
        let raw = VECTOR.replace(
            "std::vector<char>",
            "std::__1::vector<char, std::__1::allocator<char> >",
        );
        assert_eq!(kind(&raw), kind(VECTOR));
    }

    #[test]
    fn a_vector_with_an_old_layout_needs_a_deeper_dump() {
        assert_eq!(
            kind(OLD_VECTOR),
            Kind::HiddenVector {
                elem: Some("float".to_string())
            }
        );
        assert_eq!(
            kind(OLD_VECTOR_DEEP),
            Kind::Vector {
                begin: 0x1_0000_8000,
                end: 0x1_0000_8018,
                elem: Some("float".to_string()),
            }
        );
    }

    #[test]
    fn other_objects_are_not_buffers() {
        for text in [
            STRUCT,
            BOOL_VECTOR,
            "0x00000001000514f0: (int) x = 7",
            "0x000000096aeec2b0: (int (*)()) $1 = 0x00000001000008c4",
            "0x00000001000514f0: (std::map<int, std::vector<float> >) mp = {",
            "0x000000016fdfe7d8: (float *) p = <variable not available>",
        ] {
            assert_eq!(kind(text), Kind::Other, "{text}");
        }
    }

    #[test]
    fn only_a_path_goes_to_frame_variable() {
        for path in [
            "x",
            "matrix.matrix",
            "this->m[2].data_",
            "*p",
            "&M",
            "ns::g",
            "::g",
        ] {
            assert!(is_variable_path(path), "{path}");
        }
        for text in [
            "p + 4", "m.data()", "a b", "`x`", "x; y", "(*p).q", "-g", "",
        ] {
            assert!(!is_variable_path(text), "{text}");
        }
    }
}
