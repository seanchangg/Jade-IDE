//! PDF documents through CoreGraphics: open a file, read the page sizes, and
//! draw one page into a bitmap.
//!
//! CoreGraphics is the PDF engine of macOS (Preview draws with it). Jade
//! calls its C API directly, so the feature adds no crate. The view of a PDF
//! tab is in [`crate::panels::pdf_view`].
//!
//! A [`PdfDoc`] keeps the bytes of the file in memory. A tool that writes the
//! file again (a LaTeX build) thus cannot change the pages during a draw. All
//! CoreGraphics calls on one document go through one lock, so a document can
//! go to a background thread.

use std::path::Path;

/// True for a `.pdf` path. A PDF tab shows pages, not text.
pub fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// One drawn page: `w` x `h` pixels, four bytes each in B, G, R, A order,
/// the top row first. This is the byte order of `gpui::RenderImage`.
pub struct PageBitmap {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
}

/// The size of a page that has no usable box: US Letter in points.
const FALLBACK_SIZE: (f32, f32) = (612.0, 792.0);

#[cfg(target_os = "macos")]
mod cg {
    use std::ffi::{c_char, c_int, c_void};

    use core_foundation_sys::data::CFDataRef;

    pub type CGDataProviderRef = *mut c_void;
    pub type CGPDFDocumentRef = *mut c_void;
    pub type CGPDFPageRef = *mut c_void;
    pub type CGColorSpaceRef = *mut c_void;
    pub type CGContextRef = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGRect {
        pub x: f64,
        pub y: f64,
        pub w: f64,
        pub h: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CGAffineTransform {
        pub a: f64,
        pub b: f64,
        pub c: f64,
        pub d: f64,
        pub tx: f64,
        pub ty: f64,
    }

    /// `kCGPDFCropBox`: the part of the page that a viewer shows.
    pub const CROP_BOX: c_int = 1;
    /// `kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little`: the
    /// bytes in memory are B, G, R, A.
    pub const BGRA: u32 = 2 | (2 << 12);
    /// `kCGInterpolationHigh`, for the pictures in a page.
    pub const INTERPOLATION_HIGH: c_int = 3;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGDataProviderCreateWithCFData(data: CFDataRef) -> CGDataProviderRef;
        pub fn CGDataProviderRelease(provider: CGDataProviderRef);
        pub fn CGPDFDocumentCreateWithProvider(provider: CGDataProviderRef) -> CGPDFDocumentRef;
        pub fn CGPDFDocumentRelease(doc: CGPDFDocumentRef);
        pub fn CGPDFDocumentIsUnlocked(doc: CGPDFDocumentRef) -> bool;
        pub fn CGPDFDocumentUnlockWithPassword(
            doc: CGPDFDocumentRef,
            password: *const c_char,
        ) -> bool;
        pub fn CGPDFDocumentGetNumberOfPages(doc: CGPDFDocumentRef) -> usize;
        /// `number` starts at 1. The page belongs to the document.
        pub fn CGPDFDocumentGetPage(doc: CGPDFDocumentRef, number: usize) -> CGPDFPageRef;
        pub fn CGPDFPageGetBoxRect(page: CGPDFPageRef, kind: c_int) -> CGRect;
        pub fn CGPDFPageGetRotationAngle(page: CGPDFPageRef) -> c_int;
        pub fn CGPDFPageGetDrawingTransform(
            page: CGPDFPageRef,
            kind: c_int,
            rect: CGRect,
            rotate: c_int,
            preserve_aspect_ratio: bool,
        ) -> CGAffineTransform;
        pub fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        pub fn CGColorSpaceRelease(space: CGColorSpaceRef);
        pub fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        pub fn CGContextRelease(ctx: CGContextRef);
        pub fn CGContextSetRGBFillColor(ctx: CGContextRef, r: f64, g: f64, b: f64, a: f64);
        pub fn CGContextFillRect(ctx: CGContextRef, rect: CGRect);
        pub fn CGContextScaleCTM(ctx: CGContextRef, sx: f64, sy: f64);
        pub fn CGContextConcatCTM(ctx: CGContextRef, transform: CGAffineTransform);
        pub fn CGContextSetInterpolationQuality(ctx: CGContextRef, quality: c_int);
        pub fn CGContextDrawPDFPage(ctx: CGContextRef, page: CGPDFPageRef);
    }
}

/// An open PDF document.
#[cfg(target_os = "macos")]
pub struct PdfDoc {
    doc: cg::CGPDFDocumentRef,
    /// One CoreGraphics call on the document at a time.
    lock: std::sync::Mutex<()>,
    /// The size of each page in points, as a viewer shows it: the crop box
    /// with the page rotation applied.
    sizes: Vec<(f32, f32)>,
}

// The document pointer is used only under `lock`, and CoreGraphics lets a
// document move between threads.
#[cfg(target_os = "macos")]
unsafe impl Send for PdfDoc {}
#[cfg(target_os = "macos")]
unsafe impl Sync for PdfDoc {}

#[cfg(target_os = "macos")]
impl Drop for PdfDoc {
    fn drop(&mut self) {
        unsafe { cg::CGPDFDocumentRelease(self.doc) };
    }
}

#[cfg(target_os = "macos")]
impl PdfDoc {
    /// Read `path` and open it. The message of an error is for the user.
    pub fn open(path: &Path) -> Result<PdfDoc, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("Could not read the file: {e}."))?;
        Self::from_bytes(bytes)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<PdfDoc, String> {
        use core_foundation::base::TCFType;

        // The data object keeps `bytes` (no copy), and the document keeps
        // the data object.
        let data = core_foundation::data::CFData::from_arc(std::sync::Arc::new(bytes));
        let doc = unsafe {
            let provider = cg::CGDataProviderCreateWithCFData(data.as_concrete_TypeRef());
            if provider.is_null() {
                return Err("Could not read the file.".into());
            }
            let doc = cg::CGPDFDocumentCreateWithProvider(provider);
            cg::CGDataProviderRelease(provider);
            doc
        };
        if doc.is_null() {
            return Err("This file is not a PDF document.".into());
        }
        // From here, `Drop` releases the document on each return.
        let mut pdf = PdfDoc {
            doc,
            lock: std::sync::Mutex::new(()),
            sizes: Vec::new(),
        };
        unsafe {
            // A document with an owner password only opens with the empty
            // user password.
            if !cg::CGPDFDocumentIsUnlocked(doc)
                && !cg::CGPDFDocumentUnlockWithPassword(doc, c"".as_ptr())
            {
                return Err("This PDF needs a password.".into());
            }
            let count = cg::CGPDFDocumentGetNumberOfPages(doc);
            if count == 0 {
                return Err("This PDF has no pages.".into());
            }
            pdf.sizes = (1..=count)
                .map(|number| page_size(cg::CGPDFDocumentGetPage(doc, number)))
                .collect();
        }
        Ok(pdf)
    }

    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// The size of page `index` (from 0) in points.
    pub fn page_size(&self, index: usize) -> Option<(f32, f32)> {
        self.sizes.get(index).copied()
    }

    /// Draw page `index` (from 0) on white paper into a `w` x `h` bitmap.
    /// The page fills the bitmap, so the caller gives a size with the
    /// proportions of [`page_size`](Self::page_size).
    pub fn render(&self, index: usize, w: u32, h: u32) -> Option<PageBitmap> {
        let (page_w, page_h) = self.page_size(index)?;
        if w == 0 || h == 0 {
            return None;
        }
        let (cols, rows) = (w as usize, h as usize);
        let mut bgra = vec![0u8; cols.checked_mul(rows)?.checked_mul(4)?];
        let full = |w: f64, h: f64| cg::CGRect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        };
        let _one_at_a_time = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let page = cg::CGPDFDocumentGetPage(self.doc, index + 1);
            if page.is_null() {
                return None;
            }
            let space = cg::CGColorSpaceCreateDeviceRGB();
            let ctx = cg::CGBitmapContextCreate(
                bgra.as_mut_ptr().cast(),
                cols,
                rows,
                8,
                cols * 4,
                space,
                cg::BGRA,
            );
            cg::CGColorSpaceRelease(space);
            if ctx.is_null() {
                return None;
            }
            cg::CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
            cg::CGContextFillRect(ctx, full(w as f64, h as f64));
            cg::CGContextSetInterpolationQuality(ctx, cg::INTERPOLATION_HIGH);
            // The drawing transform puts the crop box on a rectangle with
            // the page rotation applied, but it does not make a page larger.
            // So it maps to the page's own size, and the context scale does
            // the zoom.
            cg::CGContextScaleCTM(ctx, w as f64 / page_w as f64, h as f64 / page_h as f64);
            cg::CGContextConcatCTM(
                ctx,
                cg::CGPDFPageGetDrawingTransform(
                    page,
                    cg::CROP_BOX,
                    full(page_w as f64, page_h as f64),
                    0,
                    true,
                ),
            );
            cg::CGContextDrawPDFPage(ctx, page);
            cg::CGContextRelease(ctx);
        }
        Some(PageBitmap { w, h, bgra })
    }
}

/// The shown size of a page in points: its crop box, turned by its rotation.
#[cfg(target_os = "macos")]
unsafe fn page_size(page: cg::CGPDFPageRef) -> (f32, f32) {
    if page.is_null() {
        return FALLBACK_SIZE;
    }
    let rect = cg::CGPDFPageGetBoxRect(page, cg::CROP_BOX);
    let (w, h) = (rect.w.abs() as f32, rect.h.abs() as f32);
    if !(w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0) {
        return FALLBACK_SIZE;
    }
    if cg::CGPDFPageGetRotationAngle(page).rem_euclid(180) == 90 {
        (h, w)
    } else {
        (w, h)
    }
}

/// Other systems have no CoreGraphics. The tab shows the message.
#[cfg(not(target_os = "macos"))]
pub struct PdfDoc;

#[cfg(not(target_os = "macos"))]
impl PdfDoc {
    pub fn open(_path: &Path) -> Result<PdfDoc, String> {
        Err("The PDF view needs macOS.".into())
    }

    pub fn from_bytes(_bytes: Vec<u8>) -> Result<PdfDoc, String> {
        Err("The PDF view needs macOS.".into())
    }

    pub fn page_count(&self) -> usize {
        0
    }

    pub fn page_size(&self, _index: usize) -> Option<(f32, f32)> {
        let _ = FALLBACK_SIZE;
        None
    }

    pub fn render(&self, _index: usize, _w: u32, _h: u32) -> Option<PageBitmap> {
        None
    }
}

/// A small PDF for tests. Each page is `(width, height, rotation)` in points
/// and degrees. Page `i` has one filled rectangle on its lower left quarter
/// (before the rotation): red, green, blue, then red again.
#[cfg(test)]
pub(crate) fn sample_pdf(pages: &[(u32, u32, u32)]) -> Vec<u8> {
    const INKS: [&str; 3] = ["1 0 0", "0 1 0", "0 0 1"];
    let kids: Vec<String> = (0..pages.len())
        .map(|i| format!("{} 0 R", 3 + 2 * i))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            pages.len()
        ),
    ];
    for (i, (w, h, rotate)) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Rotate {rotate} \
             /Resources << >> /Contents {} 0 R >>",
            4 + 2 * i
        ));
        let ink = INKS[i % INKS.len()];
        let content = format!("{ink} rg 0 0 {} {} re f", w / 2, h / 2);
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The pixel at `(x, y)` as `[r, g, b, a]`.
    fn rgba(bitmap: &PageBitmap, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * bitmap.w as usize + x as usize) * 4;
        let p = &bitmap.bgra[i..i + 4];
        [p[2], p[1], p[0], p[3]]
    }

    fn is_ink(p: [u8; 4], ink: usize) -> bool {
        (0..3).all(|c| if c == ink { p[c] > 200 } else { p[c] < 60 }) && p[3] == 255
    }

    fn is_paper(p: [u8; 4]) -> bool {
        p == [255, 255, 255, 255]
    }

    #[test]
    fn only_the_pdf_extension_is_a_pdf() {
        assert!(is_pdf(Path::new("docs/board.pdf")));
        assert!(is_pdf(Path::new("SCHEMATIC.PDF")));
        assert!(!is_pdf(Path::new("notes.md")));
        assert!(!is_pdf(Path::new("pdf")));
    }

    #[test]
    fn a_document_gives_its_page_count_and_sizes() {
        let doc = PdfDoc::from_bytes(sample_pdf(&[(200, 100, 0), (300, 400, 0), (200, 100, 90)]))
            .expect("the sample opens");
        assert_eq!(doc.page_count(), 3);
        assert_eq!(doc.page_size(0), Some((200.0, 100.0)));
        assert_eq!(doc.page_size(1), Some((300.0, 400.0)));
        // A quarter turn swaps the sides.
        assert_eq!(doc.page_size(2), Some((100.0, 200.0)));
        assert_eq!(doc.page_size(3), None);
    }

    #[test]
    fn a_page_draws_upright_on_white_paper() {
        let doc = PdfDoc::from_bytes(sample_pdf(&[(200, 100, 0), (300, 400, 0)])).unwrap();
        // Page 0 at twice its size: the lower left quarter is red.
        let page = doc.render(0, 400, 200).expect("page 0 draws");
        assert_eq!((page.w, page.h, page.bgra.len()), (400, 200, 400 * 200 * 4));
        assert!(is_ink(rgba(&page, 100, 150), 0), "lower left is red");
        assert!(is_paper(rgba(&page, 300, 150)), "lower right is paper");
        assert!(is_paper(rgba(&page, 100, 50)), "upper left is paper");
        assert!(is_paper(rgba(&page, 300, 50)), "upper right is paper");
        // Page 1 at half its size: the lower left quarter is green.
        let page = doc.render(1, 150, 200).expect("page 1 draws");
        assert!(is_ink(rgba(&page, 37, 150), 1), "lower left is green");
        assert!(is_paper(rgba(&page, 112, 50)));
        assert!(doc.render(2, 10, 10).is_none(), "no page 2");
        assert!(doc.render(0, 0, 10).is_none(), "no empty bitmap");
    }

    #[test]
    fn a_rotated_page_draws_turned() {
        // A quarter turn clockwise moves the lower left quarter to the
        // upper left.
        let doc = PdfDoc::from_bytes(sample_pdf(&[(200, 100, 90)])).unwrap();
        let page = doc.render(0, 100, 200).unwrap();
        assert!(is_ink(rgba(&page, 25, 50), 0), "upper left is red");
        assert!(is_paper(rgba(&page, 75, 50)));
        assert!(is_paper(rgba(&page, 25, 150)));
        assert!(is_paper(rgba(&page, 75, 150)));
    }

    #[test]
    fn a_file_that_is_not_a_pdf_gives_an_error() {
        let err = PdfDoc::from_bytes(b"int main() { return 0; }\n".to_vec())
            .err()
            .expect("text is not a PDF");
        assert_eq!(err, "This file is not a PDF document.");
        let missing = PdfDoc::open(Path::new("/nonexistent/jade/none.pdf"));
        assert!(missing
            .err()
            .unwrap()
            .starts_with("Could not read the file"));
    }
}
