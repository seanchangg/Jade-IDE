//! The matrix view of the debugger: the bytes of a buffer, shown as rows and
//! columns of numbers.
//!
//! LLDB gives the raw bytes (`jade_debug::BufferData`). This module finds the
//! number type and the shape, and reads the numbers. A buffer in C++ often has
//! no type (`std::vector<char>`, `void *`, a Metal buffer), so both are a
//! guess that the user can change. No GPUI here; `panels::matrix_view` draws.

use jade_debug::{BufferData, LocalVariable};

/// The most bytes that one view reads from the program.
pub const MAX_BYTES: usize = 8 << 20;

/// The number type of the elements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dtype {
    F32,
    F16,
    Bf16,
    F64,
    I32,
    U32,
    I64,
    U64,
    I16,
    U16,
    I8,
    U8,
}

impl Dtype {
    pub const ALL: [Dtype; 12] = [
        Dtype::F32,
        Dtype::F16,
        Dtype::Bf16,
        Dtype::F64,
        Dtype::I32,
        Dtype::U32,
        Dtype::I64,
        Dtype::U64,
        Dtype::I16,
        Dtype::U16,
        Dtype::I8,
        Dtype::U8,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Dtype::F32 => "f32",
            Dtype::F16 => "f16",
            Dtype::Bf16 => "bf16",
            Dtype::F64 => "f64",
            Dtype::I32 => "i32",
            Dtype::U32 => "u32",
            Dtype::I64 => "i64",
            Dtype::U64 => "u64",
            Dtype::I16 => "i16",
            Dtype::U16 => "u16",
            Dtype::I8 => "i8",
            Dtype::U8 => "u8",
        }
    }

    pub fn size(self) -> usize {
        match self {
            Dtype::F64 | Dtype::I64 | Dtype::U64 => 8,
            Dtype::F32 | Dtype::I32 | Dtype::U32 => 4,
            Dtype::F16 | Dtype::Bf16 | Dtype::I16 | Dtype::U16 => 2,
            Dtype::I8 | Dtype::U8 => 1,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, Dtype::F32 | Dtype::F16 | Dtype::Bf16 | Dtype::F64)
    }

    /// The type for a C++ element type. `None` for a type that says nothing
    /// about the content (`void`, `char` bytes, a struct).
    pub fn of_cpp(name: &str) -> Option<Dtype> {
        let name = name
            .trim_start_matches("const ")
            .trim_end_matches(" const")
            .trim_start_matches("std::")
            .trim();
        Some(match name {
            "float" | "float32_t" | "simd_float1" => Dtype::F32,
            "double" | "float64_t" => Dtype::F64,
            "half" | "_Float16" | "__fp16" | "float16_t" => Dtype::F16,
            "bfloat" | "bfloat16_t" | "__bf16" => Dtype::Bf16,
            "int" | "int32_t" => Dtype::I32,
            "unsigned int" | "unsigned" | "uint32_t" | "uint" => Dtype::U32,
            "long" | "long long" | "int64_t" | "ssize_t" | "ptrdiff_t" => Dtype::I64,
            "unsigned long" | "unsigned long long" | "uint64_t" | "size_t" => Dtype::U64,
            "short" | "int16_t" => Dtype::I16,
            "unsigned short" | "uint16_t" | "ushort" => Dtype::U16,
            "signed char" | "int8_t" => Dtype::I8,
            _ => return None,
        })
    }

    /// The number in the first bytes of `b`. `b` has [`Dtype::size`] bytes.
    fn read(self, b: &[u8]) -> f64 {
        fn arr<const N: usize>(b: &[u8]) -> [u8; N] {
            b[..N].try_into().unwrap_or([0; N])
        }
        match self {
            Dtype::F32 => f32::from_le_bytes(arr(b)) as f64,
            Dtype::F64 => f64::from_le_bytes(arr(b)),
            Dtype::F16 => half(u16::from_le_bytes(arr(b))),
            Dtype::Bf16 => f32::from_bits((u16::from_le_bytes(arr(b)) as u32) << 16) as f64,
            Dtype::I32 => i32::from_le_bytes(arr(b)) as f64,
            Dtype::U32 => u32::from_le_bytes(arr(b)) as f64,
            Dtype::I64 => i64::from_le_bytes(arr(b)) as f64,
            Dtype::U64 => u64::from_le_bytes(arr(b)) as f64,
            Dtype::I16 => i16::from_le_bytes(arr(b)) as f64,
            Dtype::U16 => u16::from_le_bytes(arr(b)) as f64,
            Dtype::I8 => b[0] as i8 as f64,
            Dtype::U8 => b[0] as f64,
        }
    }
}

/// An IEEE half-precision number.
fn half(bits: u16) -> f64 {
    let sign = if bits >> 15 == 1 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x3ff) as f64;
    sign * match exp {
        0 => frac * 2f64.powi(-24),
        31 if frac == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        _ => (1.0 + frac / 1024.0) * 2f64.powi(exp - 15),
    }
}

/// The type of bytes with no C++ number type. Small whole numbers look like
/// floats very near to zero, and floats look like very large whole numbers.
fn guess_dtype(bytes: &[u8], size: usize) -> Dtype {
    let (int, uint, float, limit) = match size {
        8 => (Dtype::I64, Dtype::U64, Dtype::F64, (1u64 << 40) as f64),
        4 => (Dtype::I32, Dtype::U32, Dtype::F32, (1u64 << 24) as f64),
        2 => return Dtype::F16,
        _ => return Dtype::U8,
    };
    let mut any = false;
    let mut negative = false;
    for b in bytes.chunks_exact(size).take(1 << 16) {
        let v = int.read(b);
        if v.abs() >= limit {
            return float;
        }
        any |= v != 0.0;
        negative |= v < 0.0;
    }
    match (any, negative) {
        (false, _) => float,
        (_, true) => int,
        _ => uint,
    }
}

/// The rows and the columns for `n` elements when nothing says the shape: a
/// square when `n` is one, or else 16 columns.
fn guess_shape(n: u64) -> (u64, u64) {
    let side = (n as f64).sqrt().round() as u64;
    if side > 1 && side * side == n {
        return (side, side);
    }
    let cols = n.clamp(1, 16);
    (n.div_ceil(cols).max(1), cols)
}

/// The numbers of one buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct Matrix {
    pub data: BufferData,
    pub dtype: Dtype,
    pub rows: usize,
    pub cols: usize,
    pub stats: Stats,
}

/// A summary of the elements that the view shows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// The elements that were read. It is less than rows × columns when the
    /// buffer ends before, or when it is larger than [`MAX_BYTES`].
    pub count: usize,
    pub nonzero: usize,
    /// NaN and infinity.
    pub bad: usize,
    /// Of the finite elements.
    pub min: f64,
    pub max: f64,
    pub mean: f64,
}

/// What the user set. `None` is a guess.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shape {
    pub rows: Option<u64>,
    pub cols: Option<u64>,
    pub dtype: Option<Dtype>,
}

impl Matrix {
    /// `named` is the shape from the names of other members
    /// ([`named_shape`]).
    pub fn new(data: BufferData, set: Shape, named: Option<(u64, u64)>) -> Matrix {
        let total = data.total_bytes.unwrap_or(data.bytes.len() as u64);
        // `malloc` gives a little more memory than the program asks for. A much
        // larger buffer is not the one that `rows` and `cols` describe.
        let slack = match data.total_bytes {
            Some(total) => (total / 4).max(64),
            None => u64::MAX,
        };
        let agrees = |(r, c): (u64, u64), size: u64| {
            r.checked_mul(c)
                .and_then(|n| n.checked_mul(size))
                .and_then(|bytes| total.checked_sub(bytes))
                .is_some_and(|rest| rest < slack)
        };
        let named = named.filter(|(r, c)| *r > 0 && *c > 0);
        let dtype = set.dtype.unwrap_or_else(|| {
            if let Some(dtype) = data.elem_type.as_deref().and_then(Dtype::of_cpp) {
                return dtype;
            }
            // `rows × cols` elements in `total` bytes give the size of one. With
            // no known total each size agrees, so that tells nothing.
            let known = named.filter(|_| data.total_bytes.is_some());
            let size = known.and_then(|n| [8, 4, 2, 1].into_iter().find(|size| agrees(n, *size)));
            let bytes = matches!(data.elem_type.as_deref(), Some(t) if t.contains("char") || t == "uint8_t" || t == "bool");
            let size = size.unwrap_or(if bytes { 1 } else { 4 });
            guess_dtype(&data.bytes, size as usize)
        });
        let n = total / dtype.size() as u64;
        let from_type = match data.extents.as_slice() {
            [] | [_] => None,
            [rest @ .., cols] => Some((rest.iter().product(), *cols)),
        };
        let (rows, cols) = match (set.rows, set.cols) {
            (Some(r), Some(c)) => (r, c),
            (Some(r), None) => (r, n.div_ceil(r.max(1)).max(1)),
            (None, Some(c)) => (n.div_ceil(c.max(1)).max(1), c),
            (None, None) => from_type
                .or(named.filter(|n| agrees(*n, dtype.size() as u64)))
                .unwrap_or_else(|| guess_shape(n)),
        };
        let mut matrix = Matrix {
            data,
            dtype,
            rows: rows.clamp(1, 1 << 28) as usize,
            cols: cols.clamp(1, 1 << 20) as usize,
            stats: Stats::default(),
        };
        matrix.stats = matrix.count();
        matrix
    }

    /// The element at a place, or `None` when Jade did not read it.
    pub fn at(&self, row: usize, col: usize) -> Option<f64> {
        if col >= self.cols {
            return None;
        }
        let size = self.dtype.size();
        let at = row
            .checked_mul(self.cols)?
            .checked_add(col)?
            .checked_mul(size)?;
        let bytes = self.data.bytes.get(at..at.checked_add(size)?)?;
        Some(self.dtype.read(bytes))
    }

    fn count(&self) -> Stats {
        let mut s = Stats {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            ..Stats::default()
        };
        let mut sum = 0.0;
        let shown = self.rows.saturating_mul(self.cols);
        for b in self.data.bytes.chunks_exact(self.dtype.size()).take(shown) {
            let v = self.dtype.read(b);
            s.count += 1;
            s.nonzero += (v != 0.0) as usize;
            if v.is_finite() {
                s.min = s.min.min(v);
                s.max = s.max.max(v);
                sum += v;
            } else {
                s.bad += 1;
            }
        }
        let finite = s.count - s.bad;
        if finite == 0 {
            (s.min, s.max) = (0.0, 0.0);
        } else {
            s.mean = sum / finite as f64;
        }
        s
    }

    /// The size of `v` against the largest element, from 0 to 1.
    pub fn strength(&self, v: f64) -> f32 {
        let top = self.stats.min.abs().max(self.stats.max.abs());
        if !v.is_finite() || top == 0.0 {
            return 0.0;
        }
        (v.abs() / top) as f32
    }

    /// The overview: at most `side` × `side` cells, each with the largest
    /// strength of its elements. `None` for a part that Jade did not read.
    pub fn overview(&self, side: usize) -> Overview {
        let (h, w) = (self.rows.min(side), self.cols.min(side));
        let mut cells = vec![None; h * w];
        let size = self.dtype.size();
        let read = self.data.bytes.len() / size;
        for (i, b) in self.data.bytes.chunks_exact(size).enumerate().take(read) {
            let (r, c) = (i / self.cols, i % self.cols);
            if r >= self.rows {
                break;
            }
            let cell: &mut Option<f32> = &mut cells[r * h / self.rows * w + c * w / self.cols];
            let v = self.strength(self.dtype.read(b));
            *cell = Some(cell.map_or(v, |old| old.max(v)));
        }
        Overview { w, h, cells }
    }
}

/// See [`Matrix::overview`].
#[derive(Debug, Clone, PartialEq)]
pub struct Overview {
    pub w: usize,
    pub h: usize,
    pub cells: Vec<Option<f32>>,
}

/// The text of one element.
pub fn format_value(v: f64, dtype: Dtype) -> String {
    if !dtype.is_float() {
        return format!("{v:.0}");
    }
    let a = v.abs();
    if v == 0.0 {
        "0".to_string()
    } else if !v.is_finite() {
        format!("{v}")
    } else if (1e-3..1e5).contains(&a) {
        format!("{v:.4}")
    } else {
        format!("{v:.2e}")
    }
}

/// True when the matrix view can show a variable of this type.
fn is_buffer(var: &LocalVariable) -> bool {
    let t = var
        .type_
        .trim_end_matches('&')
        .trim()
        .trim_start_matches("const ");
    if t.contains("MTL::Buffer") || t.contains("MTLBuffer") {
        return true;
    }
    if t.starts_with("std::") {
        // Not a container of containers, and not a smart pointer or a string.
        let inner = t.split_once('<').map_or("", |(_, i)| i);
        return ["std::vector<", "std::array<"]
            .iter()
            .any(|p| t.starts_with(p))
            && !inner.starts_with("std::")
            && !inner.starts_with("bool");
    }
    let element = t.trim_end_matches([
        '*', ']', '[', ' ', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9',
    ]);
    let element = element.split(['[', '*']).next().unwrap_or("").trim();
    let pointers = t.matches('*').count();
    let numbers = Dtype::of_cpp(element).is_some()
        || matches!(
            element,
            "void" | "char" | "unsigned char" | "uint8_t" | "std::byte"
        );
    // `char *` is text most of the time, and the value of `argv` is no buffer.
    let text = matches!(element, "char") && pointers == 1 && var.value.contains('"');
    let null = pointers == 1
        && var
            .value
            .trim_start_matches("0x")
            .bytes()
            .all(|b| b == b'0');
    numbers && !text && !null && (pointers == 1 || (pointers == 0 && t.contains('[')))
}

/// The expression to show as a matrix for a variable: the variable itself, or
/// the only buffer in a struct (`Matrix { rows, cols, data }`).
pub fn target(var: &LocalVariable) -> Option<&str> {
    if is_buffer(var) {
        return var.path.as_deref();
    }
    // A container that is not a buffer has elements, not members.
    if var.type_.starts_with("std::") {
        return None;
    }
    let mut buffers = var.children.iter().flatten().filter(|c| is_buffer(c));
    let first = buffers.next()?;
    buffers.next().is_none().then_some(first.path.as_deref())?
}

/// The shape that the members next to `path` give: `rows` and `cols` in the
/// struct that holds the buffer, or in the same function.
pub fn named_shape(locals: &[LocalVariable], path: &str) -> Option<(u64, u64)> {
    fn siblings<'a>(vars: &'a [LocalVariable], path: &str) -> Option<&'a [LocalVariable]> {
        if vars.iter().any(|v| v.path.as_deref() == Some(path)) {
            return Some(vars);
        }
        vars.iter()
            .find_map(|v| siblings(v.children.as_deref()?, path))
    }
    let vars = siblings(locals, path)?;
    let find = |names: &[&str]| {
        vars.iter().find_map(|v| {
            let name = v.name.to_ascii_lowercase();
            let name = name.strip_prefix("m_").unwrap_or(&name).trim_matches('_');
            names.contains(&name).then(|| v.value.parse().ok())?
        })
    };
    Some((
        find(&["rows", "nrows", "n_rows", "num_rows", "height"])?,
        find(&["cols", "ncols", "n_cols", "num_cols", "columns", "width"])?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(bytes: Vec<u8>, elem: Option<&str>) -> BufferData {
        BufferData {
            address: 0x1000,
            total_bytes: Some(bytes.len() as u64),
            bytes,
            elem_type: elem.map(String::from),
            extents: Vec::new(),
        }
    }

    fn u32s(v: impl IntoIterator<Item = u32>) -> Vec<u8> {
        v.into_iter().flat_map(u32::to_le_bytes).collect()
    }

    fn f32s(v: impl IntoIterator<Item = f32>) -> Vec<u8> {
        v.into_iter().flat_map(f32::to_le_bytes).collect()
    }

    fn var(name: &str, type_: &str, value: &str, path: &str) -> LocalVariable {
        LocalVariable {
            name: name.into(),
            type_: type_.into(),
            value: value.into(),
            path: Some(path.into()),
            children: None,
            expandable: None,
        }
    }

    /// `struct Matrix { uint32_t rows, cols; size_t elem_size; std::vector<char> matrix; }`
    fn matrix_struct() -> LocalVariable {
        let mut m = var("out", "Matrix &", "0x16f: {…}", "out");
        m.children = Some(vec![
            var("rows", "uint32_t", "4", "out.rows"),
            var("cols", "uint32_t", "8", "out.cols"),
            var("elem_size", "size_t", "4", "out.elem_size"),
            var("matrix", "std::vector<char>", "size=128 {…}", "out.matrix"),
        ]);
        m
    }

    #[test]
    fn bytes_get_their_type_and_shape_from_the_struct() {
        let locals = vec![var("i", "int", "0", "i"), matrix_struct()];
        assert_eq!(target(&locals[1]), Some("out.matrix"));
        assert_eq!(target(&locals[0]), None);
        let named = named_shape(&locals, "out.matrix");
        assert_eq!(named, Some((4, 8)));
        // The tile of rank 0: rows 0-1, columns 0-3 of a 4 × 8 grid.
        let tile = (0..32).map(|i| if i / 8 < 2 && i % 8 < 4 { i + 1 } else { 0 });
        let m = Matrix::new(data(u32s(tile), Some("char")), Shape::default(), named);
        assert_eq!((m.dtype, m.rows, m.cols), (Dtype::U32, 4, 8));
        assert_eq!((m.at(1, 3), m.at(1, 4)), (Some(12.0), Some(0.0)));
        assert_eq!((m.at(4, 0), m.at(0, 8)), (None, None));
        let s = m.stats;
        assert_eq!(
            (s.count, s.nonzero, s.bad, s.min, s.max),
            (32, 8, 0, 0.0, 12.0)
        );
        // The overview shows which tile has data.
        let o = m.overview(2);
        let full: Vec<bool> = o.cells.iter().map(|c| c.unwrap() > 0.0).collect();
        assert_eq!(full, [true, false, false, false]);
        assert_eq!(
            m.overview(64).cells.len(),
            32,
            "never more cells than elements"
        );
    }

    #[test]
    fn rows_and_cols_must_agree_with_the_size_of_the_buffer() {
        let guess = |bytes: Vec<u8>, elem: &str, named| {
            let m = Matrix::new(data(bytes, Some(elem)), Shape::default(), Some(named));
            (m.dtype, m.rows, m.cols)
        };
        // A heap block of 100 × 100 floats has 40960 bytes, not 40000.
        let block = f32s((0..10240).map(|i| i as f32));
        assert_eq!(
            guess(block.clone(), "float", (100, 100)),
            (Dtype::F32, 100, 100)
        );
        assert_eq!(guess(block, "char", (100, 100)), (Dtype::F32, 100, 100));
        // LLDB cannot tell the size: `rows` and `cols` give the shape only.
        let open = BufferData {
            total_bytes: None,
            ..data(f32s((0..4096).map(|i| i as f32)), None)
        };
        let m = Matrix::new(open, Shape::default(), Some((8, 16)));
        assert_eq!((m.dtype, m.rows, m.cols), (Dtype::F32, 8, 16));
        // These `rows` and `cols` are of something else.
        let other = u32s(0..4096);
        assert_eq!(
            guess(other.clone(), "unsigned int", (2, 3)),
            (Dtype::U32, 64, 64)
        );
        assert_eq!(
            guess(other, "unsigned int", (1 << 40, 1 << 40)),
            (Dtype::U32, 64, 64)
        );
    }

    #[test]
    fn the_user_and_the_type_come_before_a_guess() {
        let floats = || f32s((0..12).map(|i| i as f32 * 0.5));
        let mut d = data(floats(), Some("float"));
        assert_eq!(Matrix::new(d.clone(), Shape::default(), None).cols, 12);
        d.extents = vec![3, 4];
        let m = Matrix::new(d.clone(), Shape::default(), Some((2, 2)));
        assert_eq!((m.dtype, m.rows, m.cols), (Dtype::F32, 3, 4));
        let set = Shape {
            cols: Some(6),
            dtype: Some(Dtype::I32),
            rows: None,
        };
        let m = Matrix::new(d, set, None);
        assert_eq!((m.dtype, m.rows, m.cols), (Dtype::I32, 2, 6));
        // A Metal buffer has no type: floats and whole numbers look different.
        for (bytes, dtype) in [
            (floats(), Dtype::F32),
            (u32s(0..12), Dtype::U32),
            (u32s([1, u32::MAX, 0, 7]), Dtype::I32),
            (vec![0; 16], Dtype::F32),
        ] {
            assert_eq!(
                Matrix::new(data(bytes, None), Shape::default(), None).dtype,
                dtype
            );
        }
        assert_eq!(guess_shape(65536), (256, 256));
        assert_eq!(guess_shape(100_001), (6251, 16));
    }

    #[test]
    fn reads_each_number_type() {
        for (dtype, bytes, want) in [
            (Dtype::F16, vec![0x00, 0x3c], 1.0),
            (Dtype::F16, vec![0x01, 0x00], 2f64.powi(-24)),
            (Dtype::F16, vec![0x00, 0xc0], -2.0),
            (Dtype::Bf16, vec![0x80, 0x3f], 1.0),
            (Dtype::F64, 2.5f64.to_le_bytes().to_vec(), 2.5),
            (Dtype::I8, vec![0xff], -1.0),
            (Dtype::U8, vec![0xff], 255.0),
            (Dtype::I16, vec![0xfe, 0xff], -2.0),
            (Dtype::I64, (-9i64).to_le_bytes().to_vec(), -9.0),
        ] {
            assert_eq!(dtype.read(&bytes), want, "{dtype:?}");
        }
        assert!(half(0x7e00).is_nan() && half(0xfc00) == f64::NEG_INFINITY);
    }

    #[test]
    fn bad_numbers_and_missing_bytes_do_not_break_the_numbers() {
        let mut d = data(f32s([1.0, f32::NAN, f32::INFINITY, -3.0]), Some("float"));
        d.total_bytes = Some(1 << 30);
        let set = Shape {
            rows: Some(2),
            cols: Some(4),
            dtype: None,
        };
        let m = Matrix::new(d, set, None);
        let s = m.stats;
        assert_eq!(
            (s.count, s.bad, s.min, s.max, s.mean),
            (4, 2, -3.0, 1.0, -1.0)
        );
        assert_eq!((m.at(1, 0), m.strength(f64::NAN)), (None, 0.0));
        assert_eq!(m.overview(8).cells[4], None);
        let empty = Matrix::new(data(Vec::new(), None), Shape::default(), Some((0, 0)));
        assert_eq!((empty.rows, empty.cols, empty.at(0, 0)), (1, 1, None));
        let huge = Shape {
            rows: Some(u64::MAX),
            cols: Some(u64::MAX),
            dtype: None,
        };
        let m = Matrix::new(data(u32s([5]), Some("int")), huge, None);
        assert_eq!((m.at(0, 0), m.at(usize::MAX, 1)), (Some(5.0), None));
    }

    #[test]
    fn only_buffers_get_the_matrix_button() {
        let hex = "0x0000600000";
        for (t, value, yes) in [
            ("float *", hex, true),
            ("const float *", hex, true),
            ("float *", "0x0000000000000000", false),
            ("float[3][4]", "{…}", true),
            ("std::vector<float> &", "size=3 {…}", true),
            ("std::vector<std::vector<float>>", "size=3 {…}", false),
            ("std::string", "\"hi\"", false),
            ("MTL::Buffer *", hex, true),
            ("void *", hex, true),
            ("char *", "0x01 \"hi\"", false),
            ("char **", hex, false),
            ("Node *", hex, false),
            ("int", "3", false),
        ] {
            assert_eq!(target(&var("x", t, value, "x")).is_some(), yes, "{t}");
        }
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(format_value(65536.0, Dtype::U32), "65536");
        assert_eq!(format_value(0.5, Dtype::F32), "0.5000");
        assert_eq!(format_value(1e-9, Dtype::F32), "1.00e-9");
        assert_eq!(format_value(0.0, Dtype::F32), "0");
        assert_eq!(format_value(f64::NAN, Dtype::F32), "NaN");
    }
}
