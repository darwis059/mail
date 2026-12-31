//! Desktop uses a short-lived renderer process; mobile uses one bounded native
//! worker with cooperative cancellation. Both load only the packaged PDFium
//! library on first preview and return one bounded RGBA page.
//! No PDF scripts, links, forms actions, or document attachments are executed.
//! The desktop renderer runs in a sandbox, built from Landlock and seccomp on
//! Linux, Apple's sandbox on macOS and an AppContainer on Windows.
#[cfg(desktop)]
use std::sync::Arc;

pub(crate) const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
/// The longest side of a picture's preview.
pub(crate) const MAX_EDGE: u32 = 2880;
#[cfg(desktop)]
/// The longest side of a page at 100%.
#[cfg(desktop)]
pub(crate) const PAGE_EDGE: u32 = 1440;
#[cfg(mobile)]
pub(crate) const PAGE_EDGE: u32 = 1024;
/// The longest side of a page's bitmap, and the most pixels it has. An A4 page
/// at 300% on a display at 125% is as sharp as the display within them, and
/// takes 82 MB.
#[cfg(desktop)]
const MAX_PAGE_EDGE: u32 = 5760;
#[cfg(mobile)]
const MAX_PAGE_EDGE: u32 = 2048;
const MAX_PAGE_PIXELS: u32 = 24_000_000;
/// A preview of a longer document would spend too long on its page sizes.
const MAX_PAGES: u32 = 20_000;
const MAGIC: &[u8; 4] = b"FPD3";
/// The argument that starts the desktop executable as the PDF worker.
#[cfg(desktop)]
const WORKER: &str = "--render-pdf-page";

#[derive(Debug)]
pub(crate) struct Page {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub count: u32,
    pub index: u32,
    /// The width and height of every page, which only the first page brings.
    pub sizes: Vec<(f32, f32)>,
}

fn dimensions(width: u32, height: u32) -> Result<usize, String> {
    if width == 0
        || height == 0
        || width > MAX_PAGE_EDGE
        || height > MAX_PAGE_EDGE
        || width * height > MAX_PAGE_PIXELS
    {
        return Err("PDF page exceeds the preview pixel limit.".into());
    }
    Ok(width as usize * height as usize * 4)
}

/// The size of the bitmap for a page that shows at `width` by `height` pixels:
/// that size, or the largest of its shape within the limits.
pub(crate) fn bounded(width: f32, height: f32) -> (u32, u32) {
    let (width, height) = (f64::from(width.max(1.0)), f64::from(height.max(1.0)));
    let edge = f64::from(MAX_PAGE_EDGE);
    let scale = (edge / width.max(height))
        .min((f64::from(MAX_PAGE_PIXELS) / (width * height)).sqrt())
        .min(1.0);
    // Rounded down, a page at the limit stays within it.
    let side = |length: f64| {
        let length = length * scale;
        let whole = if scale < 1.0 {
            length.floor()
        } else {
            length.round()
        };
        whole.clamp(1.0, edge) as u32
    };
    (side(width), side(height))
}

/// The bitmap for a page of `width` by `height` points within `size`. A page
/// of that shape fills it to the pixel, so the screen shows it unscaled.
fn fitted(width: f32, height: f32, size: (u32, u32)) -> Result<(u32, u32), String> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err("Invalid PDF page dimensions.".into());
    }
    dimensions(size.0, size.1)?;
    let (width, height) = (f64::from(width), f64::from(height));
    let scale = (f64::from(size.0) / width).min(f64::from(size.1) / height);
    let side = |length: f64, whole: u32| {
        let length = length * scale;
        if f64::from(whole) - length <= 1.0 {
            whole
        } else {
            (length.round() as u32).max(1)
        }
    };
    Ok((side(width, size.0), side(height, size.1)))
}

#[cfg(desktop)]
pub(crate) async fn render(
    data: Arc<Vec<u8>>,
    index: u32,
    size: (u32, u32),
) -> Result<Page, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if data.len() > MAX_DOCUMENT_BYTES || dimensions(size.0, size.1).is_err() {
        return Err("This PDF exceeds the preview limit. Download it to view locally.".into());
    }
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let library = library_path(&executable)?;
    if !library.is_file() {
        return Err("The PDF preview component is missing from this installation. Download the file to view it locally.".into());
    }
    // Do not pass credentials, profile paths, PATH or dynamic-loader
    // overrides to PDFium.
    #[cfg(not(target_os = "windows"))]
    let mut child = tokio::process::Command::new(&executable)
        .arg(WORKER)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    // Without its sandbox the worker doesn't start at all.
    #[cfg(target_os = "windows")]
    let mut child = windows_worker::Worker::spawn(&executable, &[&executable, &library], WORKER)
        .map_err(|error| {
            tracing::warn!(%error, "Could not start the sandboxed PDF renderer");
            "Unable to preview this PDF safely on this device. Download it to view locally."
                .to_string()
        })?;
    let work = async {
        let mut input = child.stdin.take().ok_or("Missing PDF input pipe")?;
        input
            .write_all(&index.to_le_bytes())
            .await
            .map_err(|e| e.to_string())?;
        for side in [size.0, size.1] {
            input
                .write_all(&side.to_le_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        input
            .write_all(&(data.len() as u32).to_le_bytes())
            .await
            .map_err(|e| e.to_string())?;
        input.write_all(&data).await.map_err(|e| e.to_string())?;
        input.flush().await.map_err(|e| e.to_string())?;
        drop(input);
        let mut output = child.stdout.take().ok_or("Missing PDF output pipe")?;
        let mut header = [0u8; 16];
        output.read_exact(&mut header).await.map_err(|_| {
            "Unable to preview this PDF safely on this device. Download it to view locally."
                .to_string()
        })?;
        let number = |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap());
        let (count, width, height) = (number(4), number(8), number(12));
        if &header[..4] != MAGIC || count == 0 || index >= count {
            return Err("Invalid response from the PDF renderer.".into());
        }
        if count > MAX_PAGES {
            return Err("This PDF exceeds the preview limit. Download it to view locally.".into());
        }
        let mut sizes = vec![0u8; if index == 0 { count as usize * 8 } else { 0 }];
        output
            .read_exact(&mut sizes)
            .await
            .map_err(|e| e.to_string())?;
        let sizes = sizes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|size| {
                let side = |start| f32::from_le_bytes(size[start..start + 4].try_into().unwrap());
                (side(0), side(4))
            })
            .collect();
        let mut pixels = vec![0u8; dimensions(width, height)?];
        output
            .read_exact(&mut pixels)
            .await
            .map_err(|e| e.to_string())?;
        if !child.wait().await.map_err(|e| e.to_string())?.success() {
            return Err("The PDF renderer could not finish this page.".into());
        }
        Ok(Page {
            pixels,
            width,
            height,
            count,
            index,
            sizes,
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), work)
        .await
        .map_err(|_| {
            "This PDF page took too long to render. Download it to view locally.".to_string()
        })?
}

#[cfg(any(test, mobile))]
#[path = "pdf_preview_mobile.rs"]
mod mobile;
#[cfg(target_os = "windows")]
#[path = "pdf_preview_windows.rs"]
mod windows_worker;
#[cfg(mobile)]
pub use mobile::cancel_active;
#[cfg(mobile)]
pub(crate) use mobile::render;

/// Called by the thin desktop launcher BEFORE PlatformContext or the UI exists.
/// The reserved argument alone enables the worker; documents arrive only via stdin.
#[cfg(desktop)]
pub fn run_worker_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(WORKER)) {
        return None;
    }
    Some(if worker().is_ok() { 0 } else { 1 })
}

#[cfg(desktop)]
fn worker() -> Result<(), Box<dyn std::error::Error>> {
    use pdfium_render::prelude::*;
    use std::io::{Read, Write};
    #[cfg(unix)]
    close_inherited_descriptors()?;
    // Resource limits affect this child only. The parent's wall-clock deadline
    // additionally covers native code that stalls without consuming CPU time.
    #[cfg(unix)]
    unsafe {
        let cpu = libc::rlimit {
            rlim_cur: 15,
            rlim_max: 15,
        };
        let core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
            || libc::setrlimit(libc::RLIMIT_CORE, &core) != 0
        {
            return Err("Could not constrain PDF renderer".into());
        }
        #[cfg(linux_desktop)]
        {
            let memory = libc::rlimit {
                rlim_cur: 768 * 1024 * 1024,
                rlim_max: 768 * 1024 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &memory) != 0 {
                return Err("Could not limit PDF memory".into());
            }
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        }
    }
    let mut input = std::io::stdin().lock();
    let mut header = [0u8; 16];
    input.read_exact(&mut header)?;
    let number = |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap());
    let (index, size, length) = (number(0), (number(4), number(8)), number(12) as usize);
    if length > MAX_DOCUMENT_BYTES || dimensions(size.0, size.1).is_err() {
        return Err("Invalid PDF request".into());
    }
    let mut data = vec![0; length];
    input.read_exact(&mut data)?;
    let executable = std::env::current_exe()?;
    let library = library_path(&executable)?;
    let pdfium = Pdfium::new(Pdfium::bind_to_library(library)?);
    #[cfg(any(linux_desktop, target_os = "macos"))]
    sandbox()?;
    let document = pdfium.load_pdf_from_byte_slice(&data, None)?;
    let count = u32::try_from(document.pages().len())?;
    if index >= count {
        return Err("PDF page out of range".into());
    }
    // Past the limit the app refuses the document by its count alone.
    let mut sizes = Vec::new();
    if index == 0 && count <= MAX_PAGES {
        for page in document.pages().as_range() {
            // One the app can't use stands for a page that can't be measured.
            let (width, height) = document
                .pages()
                .page_size(page)
                .map_or((0.0, 0.0), |size| (size.width().value, size.height().value));
            sizes.extend_from_slice(&width.to_le_bytes());
            sizes.extend_from_slice(&height.to_le_bytes());
        }
    }
    let page = document.pages().get(index.try_into()?)?;
    let (width, height) = fitted(page.width().value, page.height().value, size)?;
    let config = PdfRenderConfig::new()
        .set_target_width(width as i32)
        .set_target_height(height as i32);
    let bitmap = page.render_with_config(&config)?;
    let (width, height) = (bitmap.width() as u32, bitmap.height() as u32);
    let expected = dimensions(width, height)?;
    let pixels = bitmap.as_rgba_bytes();
    if pixels.len() != expected {
        return Err("Invalid PDF bitmap".into());
    }
    let mut output = std::io::stdout().lock();
    output.write_all(MAGIC)?;
    for value in [count, width, height] {
        output.write_all(&value.to_le_bytes())?;
    }
    output.write_all(&sizes)?;
    output.write_all(&pixels)?;
    output.flush()?;
    Ok(())
}

/// Closes every file descriptor above stderr that the worker inherited. The
/// sandbox still lets it read and write descriptors it holds, so a socket or
/// file the app opened without close-on-exec would stay within its reach.
/// The worker needs only stdin, stdout and stderr.
#[cfg(all(unix, desktop))]
fn close_inherited_descriptors() -> std::io::Result<()> {
    #[cfg(linux_desktop)]
    {
        // close_range(2), from Linux 5.9 on, closes them in one call.
        if unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) } == 0 {
            return Ok(());
        }
    }
    let listing = if cfg!(linux_desktop) {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let open: Vec<libc::c_int> = std::fs::read_dir(listing)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&descriptor| descriptor > 2)
        .collect();
    for descriptor in open {
        // The listing's own descriptor is among them, already closed.
        unsafe { libc::close(descriptor) };
    }
    Ok(())
}

// Files arrive through stdin. Landlock leaves only the system font directories
// readable. Kernels without Landlock, such as Raspberry Pi OS's, can't limit
// file access to those directories, so there seccomp blocks opening any file
// and PDFs that rely on installed fonts render with PDFium's built-in ones.
// Seccomp also denies networking, process creation, ptrace and signal delivery.
#[cfg(linux_desktop)]
fn sandbox() -> Result<(), Box<dyn std::error::Error>> {
    use landlock::{
        ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        path_beneath_rules,
    };
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(ABI::V1))?
        .create()?
        .add_rules(path_beneath_rules(
            [
                "/usr/share/fonts",
                "/usr/local/share/fonts",
                "/etc/fonts",
                "/var/cache/fontconfig",
            ],
            AccessFs::from_read(ABI::V1),
        ))?
        .restrict_self()?;
    if !status.no_new_privs {
        return Err("PDF sandbox requires no_new_privs".into());
    }
    let read_fonts = match status.ruleset {
        RulesetStatus::FullyEnforced => true,
        RulesetStatus::NotEnforced => false,
        // Part of the file access would remain unrestricted.
        RulesetStatus::PartiallyEnforced => {
            return Err("PDF sandbox requires full Linux Landlock support".into());
        }
    };
    let mut calls = vec![
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_close,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_lseek,
        libc::SYS_fstat,
        // glibc implements fstat() with newfstatat on an empty path.
        libc::SYS_newfstatat,
        libc::SYS_fcntl,
        libc::SYS_flock,
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_futex,
        libc::SYS_clock_gettime,
        libc::SYS_gettimeofday,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigaction,
        libc::SYS_sigaltstack,
        libc::SYS_getrandom,
        libc::SYS_sched_yield,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ];
    if read_fonts {
        calls.extend([
            libc::SYS_openat,
            libc::SYS_statx,
            libc::SYS_faccessat,
            libc::SYS_faccessat2,
            libc::SYS_getdents64,
            libc::SYS_readlinkat,
        ]);
        #[cfg(target_arch = "x86_64")]
        calls.extend([
            libc::SYS_open,
            libc::SYS_access,
            libc::SYS_stat,
            libc::SYS_lstat,
            libc::SYS_readlink,
        ]);
    }
    let filter: BpfProgram = SeccompFilter::new(
        calls.into_iter().map(|number| (number, vec![])).collect(),
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)?;
    Ok(())
}

// PDFium is loaded and the document read, so the worker only needs memory
// and the output pipe it already holds. Deny every operation mediated by the
// sandbox, including opening files and network connections. PDFs that need
// installed fonts use PDFium's built-in fonts instead. If the sandbox fails
// to initialize, the worker stops before parsing anything.
#[cfg(target_os = "macos")]
fn sandbox() -> std::io::Result<()> {
    flectar_macos_sandbox::deny_all()
}

#[cfg(desktop)]
fn library_path(executable: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let directory = executable.parent().ok_or("Missing application directory")?;
    let name = pdfium_render::prelude::Pdfium::pdfium_platform_library_name();
    #[cfg(linux_desktop)]
    {
        // Linux packages keep private libraries out of the executable directory.
        for libdir in ["../lib64/flectar-mail", "../lib/flectar-mail"] {
            let packaged = directory.join(libdir).join(&name);
            if packaged.is_file() {
                return Ok(packaged);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let packaged = directory.join("../Frameworks").join(&name);
        if packaged.is_file() {
            return Ok(packaged);
        }
    }
    Ok(directory.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_unbounded_renderer_dimensions() {
        assert!(dimensions(0, 10).is_err());
        assert!(dimensions(u32::MAX, u32::MAX).is_err());
        assert!(dimensions(MAX_PAGE_EDGE + 1, 1).is_err());
        assert!(dimensions(MAX_PAGE_EDGE, MAX_PAGE_EDGE).is_err());
        assert_eq!(dimensions(1440, 1920).unwrap(), 11_059_200);
    }

    #[test]
    fn a_page_has_the_pixels_it_shows_at_within_the_limits() {
        assert_eq!(bounded(1018.4, 1440.0), (1018, 1440));
        // A4 at 300% on a display at 125%.
        assert_eq!(bounded(3818.2, 5400.0), (3818, 5400));
        for (width, height) in [
            (8640.0, 6109.0),
            (6109.0, 8640.0),
            (5760.0, 5760.0),
            (1e9, 1.0),
            (0.0, f32::MAX),
        ] {
            let (w, h) = bounded(width, height);
            assert!(dimensions(w, h).is_ok(), "{width} by {height}");
        }
        assert_eq!(bounded(8640.0, 6109.0), (5760, 4072));

        // A4 fills a size of its shape to the pixel, whichever side rounds.
        for width in 700..760 {
            let height = (width as f32 * 841.92 / 595.32).round() as u32;
            assert_eq!(
                fitted(595.32, 841.92, (width, height)).unwrap(),
                (width, height)
            );
        }
        // Another shape keeps its own.
        assert_eq!(fitted(200.0, 100.0, (1440, 1440)).unwrap(), (1440, 720));
        assert!(fitted(f32::NAN, 1.0, (10, 10)).is_err());
        assert!(fitted(1.0, 0.0, (10, 10)).is_err());
        assert!(fitted(1.0, 1.0, (0, 10)).is_err());
    }
}
