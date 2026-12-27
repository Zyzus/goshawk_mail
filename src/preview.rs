use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use std::ffi::{c_char, c_double, c_int, c_uchar, c_void};
use std::ptr;
use std::sync::{Arc, Mutex};
#[cfg(not(test))]
use std::time::{Duration, Instant};

const MAX_FILE_BYTES: usize = 12 * 1024 * 1024;
const MAX_PAGES: i32 = 200;
const MAX_SIDE: f64 = 1600.0;
const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;

#[link(name = "poppler-glib")]
extern "C" {
    fn poppler_document_new_from_bytes(
        bytes: *mut c_void,
        password: *const c_char,
        error: *mut *mut c_void,
    ) -> *mut c_void;
    fn poppler_document_get_n_pages(document: *mut c_void) -> c_int;
    fn poppler_document_get_page(document: *mut c_void, index: c_int) -> *mut c_void;
    fn poppler_page_get_size(page: *mut c_void, width: *mut c_double, height: *mut c_double);
    fn poppler_page_render(page: *mut c_void, context: *mut c_void);
}

#[link(name = "glib-2.0")]
extern "C" {
    fn g_bytes_new_static(data: *const c_void, size: usize) -> *mut c_void;
    fn g_bytes_unref(bytes: *mut c_void);
}

#[link(name = "gobject-2.0")]
extern "C" {
    fn g_object_unref(object: *mut c_void);
}

#[link(name = "cairo")]
extern "C" {
    fn cairo_image_surface_create(format: c_int, width: c_int, height: c_int) -> *mut c_void;
    fn cairo_surface_status(surface: *mut c_void) -> c_int;
    fn cairo_create(surface: *mut c_void) -> *mut c_void;
    fn cairo_set_source_rgb(context: *mut c_void, red: c_double, green: c_double, blue: c_double);
    fn cairo_paint(context: *mut c_void);
    fn cairo_scale(context: *mut c_void, x: c_double, y: c_double);
    fn cairo_destroy(context: *mut c_void);
    fn cairo_surface_destroy(surface: *mut c_void);
    fn cairo_surface_write_to_png_stream(
        surface: *mut c_void,
        write: unsafe extern "C" fn(*mut c_void, *const c_uchar, u32) -> c_int,
        closure: *mut c_void,
    ) -> c_int;
}

// Obiekty Poppler i Cairo mają krótkie życie ograniczone do jednego renderowania.
struct Object(*mut c_void);

impl Drop for Object {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { g_object_unref(self.0) };
        }
    }
}

struct Surface(*mut c_void);

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { cairo_surface_destroy(self.0) };
    }
}

unsafe extern "C" fn write_png(closure: *mut c_void, data: *const c_uchar, length: u32) -> c_int {
    let output = &mut *(closure as *mut Vec<u8>);
    let length = length as usize;
    if output.len().saturating_add(length) > MAX_PNG_BYTES {
        return 11;
    }
    output.extend_from_slice(std::slice::from_raw_parts(data, length));
    0
}

fn render_pdf(bytes: &[u8], index: i32) -> Result<(i32, Vec<u8>), String> {
    unsafe {
        // GBytes wskazuje na bufor, który pozostaje żywy do końca renderowania.
        let data = g_bytes_new_static(bytes.as_ptr().cast(), bytes.len());
        let document = Object(poppler_document_new_from_bytes(
            data,
            ptr::null(),
            ptr::null_mut(),
        ));
        g_bytes_unref(data);
        if document.0.is_null() {
            return Err(
                "Nie można otworzyć PDF. Plik może być uszkodzony lub chroniony hasłem.".into(),
            );
        }
        let count = poppler_document_get_n_pages(document.0);
        if count <= 0 || count > MAX_PAGES || index < 0 || index >= count {
            return Err("Nieobsługiwana liczba stron lub numer strony PDF.".into());
        }
        let page = Object(poppler_document_get_page(document.0, index));
        if page.0.is_null() {
            return Err("Nie można otworzyć strony PDF.".into());
        }
        let mut width = 0.0;
        let mut height = 0.0;
        poppler_page_get_size(page.0, &mut width, &mut height);
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return Err("Niepoprawny rozmiar strony PDF.".into());
        }
        let scale = (MAX_SIDE / width.max(height)).min(2.0);
        let pixel_width = (width * scale).ceil().max(1.0) as i32;
        let pixel_height = (height * scale).ceil().max(1.0) as i32;
        let surface = Surface(cairo_image_surface_create(0, pixel_width, pixel_height));
        if cairo_surface_status(surface.0) != 0 {
            return Err("Nie można utworzyć podglądu strony.".into());
        }
        let context = cairo_create(surface.0);
        cairo_set_source_rgb(context, 1.0, 1.0, 1.0);
        cairo_paint(context);
        cairo_scale(context, scale, scale);
        poppler_page_render(page.0, context);
        cairo_destroy(context);
        let mut png: Vec<u8> = Vec::new();
        let status = cairo_surface_write_to_png_stream(
            surface.0,
            write_png,
            (&mut png as *mut Vec<u8>).cast(),
        );
        if status != 0 {
            return Err("Nie można zakodować podglądu strony.".into());
        }
        Ok((count, png))
    }
}

// Oddzielny proces ogranicza skutki awarii parsera PDF w głównym oknie.
pub fn worker(index: i32) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut bytes = Vec::new();
    std::io::stdin()
        .take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err("PDF przekracza limit rozmiaru.".into());
    }
    let (pages, png) = render_pdf(&bytes, index)?;
    let mut output = std::io::stdout().lock();
    output
        .write_all(&pages.to_le_bytes())
        .map_err(|error| error.to_string())?;
    output.write_all(&png).map_err(|error| error.to_string())
}

#[cfg(not(test))]
fn render_isolated(bytes: &[u8], index: i32) -> Result<(i32, Vec<u8>), String> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(executable);
    command.args(["--preview-pdf-worker", &index.to_string()]);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // Wyłączamy zrzuty pamięci i ograniczamy zasoby procesu renderującego.
        unsafe {
            command.pre_exec(|| {
                for (resource, limit) in [
                    (libc::RLIMIT_CORE, 0),
                    (libc::RLIMIT_AS, 768 * 1024 * 1024),
                    (libc::RLIMIT_CPU, 15),
                ] {
                    let limits = libc::rlimit {
                        rlim_cur: limit,
                        rlim_max: limit,
                    };
                    if libc::setrlimit(resource, &limits) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Nie można uruchomić podglądu PDF: {error}"))?;
    let mut input = child.stdin.take().ok_or("Brak wejścia podglądu.")?;
    let output = child.stdout.take().ok_or("Brak wyjścia podglądu.")?;
    let input_bytes = bytes.to_vec();
    let writer = std::thread::spawn(move || input.write_all(&input_bytes));
    let reader = std::thread::spawn(move || {
        let mut result = Vec::new();
        output
            .take((MAX_PNG_BYTES + 5) as u64)
            .read_to_end(&mut result)
            .map(|_| result)
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = writer.join();
            let _ = reader.join();
            return Err("Przekroczono czas renderowania PDF.".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    let result = reader
        .join()
        .map_err(|_| "Błąd odczytu podglądu.")?
        .map_err(|error| error.to_string())?;
    if !status.success() || result.len() < 12 || result.len() > MAX_PNG_BYTES + 4 {
        return Err(
            "Nie można otworzyć PDF. Plik może być uszkodzony lub chroniony hasłem.".into(),
        );
    }
    let pages = i32::from_le_bytes(result[..4].try_into().map_err(|_| "Błąd podglądu.")?);
    Ok((pages, result[4..].to_vec()))
}

#[cfg(test)]
fn render_isolated(bytes: &[u8], index: i32) -> Result<(i32, Vec<u8>), String> {
    render_pdf(bytes, index)
}

fn file_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn raster_size(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
    let le16 = |data: &[u8]| Some(u16::from_le_bytes(data.get(..2)?.try_into().ok()?) as u32);
    match mime {
        "image/png" if bytes.get(12..16)? == b"IHDR" => {
            let width = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
            let height = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
            Some((width, height))
        }
        "image/gif" => Some((le16(bytes.get(6..)?)?, le16(bytes.get(8..)?)?)),
        "image/webp" => match bytes.get(12..16)? {
            b"VP8X" => {
                let width = bytes.get(24..27)?;
                let height = bytes.get(27..30)?;
                Some((
                    1 + u32::from_le_bytes([width[0], width[1], width[2], 0]),
                    1 + u32::from_le_bytes([height[0], height[1], height[2], 0]),
                ))
            }
            b"VP8 " if bytes.get(23..26)? == [0x9d, 0x01, 0x2a] => Some((
                le16(bytes.get(26..)?)? & 0x3fff,
                le16(bytes.get(28..)?)? & 0x3fff,
            )),
            b"VP8L" if *bytes.get(20)? == 0x2f => {
                let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        },
        "image/jpeg" => {
            let mut offset = 2;
            while offset < bytes.len() {
                if *bytes.get(offset)? != 0xff {
                    return None;
                }
                while *bytes.get(offset)? == 0xff {
                    offset += 1;
                }
                let marker = *bytes.get(offset)?;
                offset += 1;
                if matches!(marker, 0xd8..=0xda) {
                    return None;
                }
                if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                    continue;
                }
                let length =
                    u16::from_be_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?) as usize;
                if length < 2 || offset + length > bytes.len() {
                    return None;
                }
                if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
                    let height =
                        u16::from_be_bytes(bytes.get(offset + 3..offset + 5)?.try_into().ok()?);
                    let width =
                        u16::from_be_bytes(bytes.get(offset + 5..offset + 7)?.try_into().ok()?);
                    return Some((u32::from(width), u32::from(height)));
                }
                offset += length;
            }
            None
        }
        _ => None,
    }
}

#[derive(Clone)]
struct Session {
    id: String,
    bytes: Arc<[u8]>,
    mime: &'static str,
}

#[derive(Default)]
pub struct PreviewStore {
    session: Mutex<Option<Session>>,
}

#[derive(Serialize)]
pub struct PreviewPage {
    pub id: String,
    pub mime: String,
    pub data: String,
    pub page: i32,
    pub pages: i32,
}

impl PreviewStore {
    pub fn open(&self, bytes: Vec<u8>) -> Result<PreviewPage, String> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err("Podgląd jest dostępny dla plików do 12 MiB.".into());
        }
        let mime = file_kind(&bytes).ok_or("Ten format nie jest obsługiwany w podglądzie.")?;
        if mime != "application/pdf" {
            let (width, height) =
                raster_size(&bytes, mime).ok_or("Nie można odczytać wymiarów obrazu.")?;
            if width == 0
                || height == 0
                || width > 12000
                || height > 12000
                || u64::from(width) * u64::from(height) > 40_000_000
            {
                return Err("Obraz przekracza limit wymiarów podglądu.".into());
            }
        }
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|error| error.to_string())?;
        let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let session = Session {
            id,
            bytes: bytes.into(),
            mime,
        };
        let page = Self::page(&session, 0)?;
        *self.session.lock().map_err(|error| error.to_string())? = Some(session);
        Ok(page)
    }

    fn page(session: &Session, index: i32) -> Result<PreviewPage, String> {
        let (pages, mime, bytes) = if session.mime == "application/pdf" {
            let (pages, png) = render_isolated(&session.bytes, index)?;
            (pages, "image/png", png)
        } else {
            if index != 0 {
                return Err("Obraz nie ma kolejnych stron.".into());
            }
            (1, session.mime, session.bytes.to_vec())
        };
        Ok(PreviewPage {
            id: session.id.clone(),
            mime: mime.into(),
            data: STANDARD.encode(bytes),
            page: index,
            pages,
        })
    }

    pub fn get(&self, id: &str, index: i32) -> Result<PreviewPage, String> {
        let session = {
            let guard = self.session.lock().map_err(|error| error.to_string())?;
            guard
                .as_ref()
                .filter(|session| session.id == id)
                .cloned()
                .ok_or("Podgląd został zamknięty.")?
        };
        Self::page(&session, index)
    }

    pub fn close(&self, id: &str) -> Result<(), String> {
        let mut guard = self.session.lock().map_err(|error| error.to_string())?;
        if guard.as_ref().is_some_and(|session| session.id == id) {
            *guard = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_page_pdf() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] >>",
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", index + 1, object));
        }
        let xref = pdf.len();
        pdf.push_str("xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        pdf.into_bytes()
    }

    #[test]
    fn renders_pdf_pages_and_releases_session() {
        let store = PreviewStore::default();
        let first = store.open(two_page_pdf()).unwrap();
        assert_eq!(first.pages, 2);
        assert_eq!(first.mime, "image/png");
        let png = STANDARD.decode(first.data).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(store.get(&first.id, 1).unwrap().page, 1);
        assert!(store.get(&first.id, 2).is_err());
        store.close(&first.id).unwrap();
        assert!(store.get(&first.id, 0).is_err());
    }

    #[test]
    fn rejects_unknown_and_large_files() {
        let store = PreviewStore::default();
        assert!(store.open(b"<svg></svg>".to_vec()).is_err());
        let mut large = vec![0; MAX_FILE_BYTES + 1];
        large[..5].copy_from_slice(b"%PDF-");
        assert!(store.open(large).is_err());
        assert!(store.open(b"%PDF-invalid".to_vec()).is_err());
    }

    #[test]
    fn identifies_raster_formats_by_signature() {
        assert_eq!(file_kind(b"GIF89a"), Some("image/gif"));
        assert_eq!(file_kind(b"\xff\xd8\xff"), Some("image/jpeg"));
        assert_eq!(file_kind(b"RIFF1234WEBP"), Some("image/webp"));
        assert_eq!(file_kind(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(file_kind(b"<html>"), None);
    }

    #[test]
    fn validates_image_dimensions_before_preview() {
        let store = PreviewStore::default();
        let small = b"GIF89a\x01\x00\x01\x00".to_vec();
        let page = store.open(small).unwrap();
        assert_eq!(page.mime, "image/gif");
        store.close(&page.id).unwrap();
        let oversized = b"GIF89a\xff\xff\xff\xff".to_vec();
        assert!(store.open(oversized).is_err());
        assert!(store.open(b"\xff\xd8\xff".to_vec()).is_err());
    }
}
