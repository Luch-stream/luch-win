//! A PDF's pages as pictures for the presenter view, with Windows' own PDF renderer (Windows.Data.Pdf, the one Edge
//! and the Photos app use; Windows 8.1 and later): no poppler to install, as luchd needs.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use windows::core::HSTRING;
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::StorageFile;
use windows::Storage::Streams::{
    Buffer, DataReader, InMemoryRandomAccessStream, InputStreamOptions,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

/// Pictures made lately, by page and width: the page asks for the current and the next one at every turn.
const KEEP: usize = 12;

/// A picture made: (page, width) and its PNG.
type Made = ((u64, u32), Vec<u8>);

pub struct Pdf {
    doc: PdfDocument,
    made: Mutex<VecDeque<Made>>,
    /// The renderer's width takes the display's scale into account (1344 px for 960 at 140 %): the pixels asked for
    /// are divided by this, learnt from the first picture.
    scale: Mutex<Option<f64>>,
}

/// The width in a PNG's header.
fn png_width(b: &[u8]) -> Option<u32> {
    (b.len() > 24 && &b[12..16] == b"IHDR")
        .then(|| u32::from_be_bytes([b[16], b[17], b[18], b[19]]))
}

fn com() {
    // SAFETY: once per thread is enough; again is harmless (S_FALSE), another apartment is left as it is.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

impl Pdf {
    pub fn open(path: &Path) -> Result<Pdf, String> {
        com();
        let full = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
        // canonicalize gives \\?\C:\..., which StorageFile does not take.
        let text = full.to_string_lossy();
        let plain = text.strip_prefix(r"\\?\").unwrap_or(&text);
        let e = |err: windows::core::Error| format!("{}: {err}", path.display());
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(plain))
            .and_then(|op| op.join())
            .map_err(e)?;
        let doc = PdfDocument::LoadFromFileAsync(&file)
            .and_then(|op| op.join())
            .map_err(e)?;
        Ok(Pdf {
            doc,
            made: Mutex::new(VecDeque::new()),
            scale: Mutex::new(None),
        })
    }

    pub fn pages(&self) -> u64 {
        self.doc.PageCount().unwrap_or(0) as u64
    }

    /// Page `n` as a PNG `width` pixels wide.
    pub fn png(&self, n: u64, width: u32) -> Option<Vec<u8>> {
        if let Some((_, b)) = self
            .made
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == (n, width))
        {
            return Some(b.clone());
        }
        com();
        let known = *self.scale.lock().unwrap();
        let ask = |k: f64| ((width as f64 / k).round() as u32).max(16);
        let mut bytes = self.render(n, ask(known.unwrap_or(1.0))).ok()?;
        if known.is_none() {
            let k = png_width(&bytes).map_or(1.0, |got| got as f64 / width.max(1) as f64);
            *self.scale.lock().unwrap() = Some(k);
            if (k - 1.0).abs() > 0.02 {
                bytes = self.render(n, ask(k)).ok()?;
            }
        }
        let mut made = self.made.lock().unwrap();
        made.push_back(((n, width), bytes.clone()));
        if made.len() > KEEP {
            made.pop_front();
        }
        Some(bytes)
    }

    fn render(&self, n: u64, width: u32) -> windows::core::Result<Vec<u8>> {
        let page = self.doc.GetPage(n as u32)?;
        let options = PdfPageRenderOptions::new()?;
        options.SetDestinationWidth(width)?;
        let stream = InMemoryRandomAccessStream::new()?;
        // PNG is the renderer's own choice of encoder when none is set.
        page.RenderWithOptionsToStreamAsync(&stream, &options)?
            .join()?;
        let size = stream.Size()? as u32;
        let input = stream.GetInputStreamAt(0)?;
        let buffer = input
            .ReadAsync(&Buffer::Create(size)?, size, InputStreamOptions::None)?
            .join()?;
        let reader = DataReader::FromBuffer(&buffer)?;
        let mut bytes = vec![0u8; buffer.Length()? as usize];
        reader.ReadBytes(&mut bytes)?;
        Ok(bytes)
    }
}

/// A PDF's pages for a TV without Luch (tvs/media.rs): pictures of the slides, made here.
impl crate::tvs::media::Pages for Pdf {
    fn count(&self) -> usize {
        self.pages() as usize
    }

    fn picture(&self, n: usize, width: u32) -> Result<Vec<u8>, String> {
        self.png(n as u64, width)
            .ok_or_else(|| format!("page {} could not be drawn", n + 1))
    }
}

/// Opens a PDF for `Player::with_pages`.
pub fn pages_of() -> crate::tvs::media::PagesOf {
    std::sync::Arc::new(|path: &Path| {
        Pdf::open(path)
            .map(|p| std::sync::Arc::new(p) as std::sync::Arc<dyn crate::tvs::media::Pages>)
    })
}
