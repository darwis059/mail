//! Where the pages of a document are, and the preview scrolling through them
//! with a renderer that needs no PDFium.
use super::*;
use slint::platform::{
    Platform, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, ModelExt, SharedString};
use std::cell::Cell;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

fn view(top: f32, height: f32, zoom: f32) -> Viewport {
    Viewport {
        top,
        height,
        zoom,
        gap: 16.0,
        density: 1.0,
    }
}

#[test]
fn pages_of_any_shape_are_as_wide_and_lie_below_each_other() {
    // A4 upright, A4 on its side, and one without a usable size.
    let sizes = [(595.0, 842.0), (842.0, 595.0), (0.0, f32::NAN)];
    let layout = Layout::new(3, &sizes, sizes[0]);
    assert_eq!((layout.count(), layout.width), (3, 1440.0));
    let heights = [0, 1, 2].map(|page| layout.page_height(page).round());
    assert_eq!(heights, [2038.0, 1018.0, 2038.0]);

    // On its own an upright page is as long as the edge, as it always was.
    let layout = Layout::new(1, &sizes, sizes[0]);
    assert_eq!((layout.width.round(), layout.height()), (1018.0, 1440.0));

    // A file can say anything about its sizes.
    for size in [
        (1.0, f32::MAX),
        (f32::MAX, 1.0),
        (-1.0, 1.0),
        (f32::INFINITY, 1.0),
    ] {
        let layout = Layout::new(500, &[size], size);
        assert!(layout.width >= 1.0 && layout.width <= 1440.0, "{size:?}");
        assert!(layout.height().is_finite() && layout.height() > 0.0);
    }
}

#[test]
fn the_page_in_the_middle_counts_and_at_the_ends_the_first_and_the_last() {
    // At 50% each page is 360 px high, with 16 px before each.
    let layout = Layout::new(10, &[], (200.0, 100.0));
    let at = |top| layout.current(&view(top, 500.0, 0.5));
    assert_eq!(at(0.0), 0);
    assert_eq!(at(125.0), 0);
    assert_eq!(at(130.0), 1);
    assert_eq!(at(10.0 * 376.0 + 16.0 - 500.0), 9);
    assert_eq!(at(1e9), 9);
    let seen = layout.in_view(&view(376.0, 500.0, 0.5));
    assert_eq!(seen, 1..=2);

    // A document shorter than the view starts with its first page.
    let layout = Layout::new(2, &[], (200.0, 100.0));
    assert_eq!(layout.current(&view(0.0, 5000.0, 0.5)), 0);
}

#[test]
fn a_page_is_drawn_with_the_pixels_it_shows_at() {
    // A4 is 1018 by 1440 px at 100%.
    let layout = Layout::new(1, &[], (595.32, 841.92));
    let size = |zoom, density, in_view| {
        let view = Viewport {
            density,
            ..view(0.0, 500.0, zoom)
        };
        layout.bitmap(0, &view, in_view)
    };
    assert_eq!(size(0.1, 1.0, true), (102, 144));
    assert_eq!(size(0.91, 1.0, true), (927, 1310));
    assert_eq!(size(2.26, 1.0, true), (2301, 3254));
    assert_eq!(size(3.0, 1.25, true), (3818, 5400));
    // Beyond the limit it is scaled up again.
    let (width, height) = size(3.0, 2.0, true);
    assert!(height <= 5760 && width * height <= 24_000_000);

    // Beside the view it is as sharp at the usual zoom, and small beyond.
    assert_eq!(size(0.91, 1.25, false), size(0.91, 1.25, true));
    assert_eq!(size(2.26, 1.0, false), (1018, 1440));
    assert_eq!(size(3.0, 1.25, false), (1018, 1440));
}

mod preview {
    slint::slint! {
        #[edition = "1.19"]
        #[library_path(look) = "ui/looks/flectar"]
        import { DocumentPreview } from "../ui/components/document-preview.slint";
        import { ZoomApi } from "../ui/components/zoom-controls.slint";
        import { LayoutMetrics } from "../ui/design-system.slint";
        import { PdfSheet } from "../ui/models.slint";
        export { ZoomApi }
        export component PreviewWindow inherits Window {
            in property <bool> open;
            in property <int> page;
            in property <int> pages;
            in property <float> pages-width;
            in property <float> pages-height;
            in property <[PdfSheet]> sheets;
            out property <length> button-size: LayoutMetrics.desktop-icon-button-size;
            callback view-pages(float, float, float, float, int);
            if root.open : DocumentPreview {
                width: 100%; height: 100%;
                takes-focus: true;
                page: root.page; pages: root.pages; sheets: root.sheets;
                pages-width: root.pages-width; pages-height: root.pages-height;
                view-pages(top, height, zoom, gap, chosen) => { root.view-pages(top, height, zoom, gap, chosen); }
            }
        }
    }
}

type Event = Box<dyn FnOnce() + Send>;

struct Events(mpsc::Sender<Event>);
impl slint::platform::EventLoopProxy for Events {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Event) -> Result<(), slint::EventLoopError> {
        let sent = self.0.send(event);
        sent.map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }
}

struct Headless(Rc<MinimalSoftwareWindow>, mpsc::Sender<Event>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn slint::platform::EventLoopProxy>> {
        Some(Box::new(Events(self.1.clone())))
    }
}

const WIDTH: u32 = 800;
const HEIGHT: u32 = 600;
/// A page that can't be drawn.
const BROKEN: u32 = 30;

/// A page twice as wide as high, in a color of its own. Its columns are blue and
/// not by turns, which scaling would mix.
fn fake(index: u32, count: u32, (width, height): Size) -> Page {
    let columns = [[index as u8, 100, 200, 255], [index as u8, 100, 0, 255]];
    Page {
        pixels: (0..width * height)
            .flat_map(|pixel| columns[(pixel % width % 2) as usize])
            .collect(),
        width,
        height,
        count,
        index,
        sizes: vec![(200.0, 100.0); if index == 0 { count as usize } else { 0 }],
    }
}

struct Reader {
    ui: preview::PreviewWindow,
    window: Rc<MinimalSoftwareWindow>,
    pages: Rc<PdfPages>,
    events: mpsc::Receiver<Event>,
    /// The pages asked of the renderer since the last look.
    asked: Arc<Mutex<Vec<(u32, Size)>>>,
    told: Rc<RefCell<Vec<String>>>,
    seen: Rc<Cell<Viewport>>,
    _runtime: tokio::runtime::Runtime,
}

impl Reader {
    fn new() -> Self {
        let (sender, events) = mpsc::channel();
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window.clone(), sender))).unwrap();
        let ui = preview::PreviewWindow::new().unwrap();
        ui.global::<preview::ZoomApi>()
            .on_resolve(|action, now, least, most| {
                crate::preview_controls::zoom_or_invalid(&action, now, least, most)
            });
        window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
        ui.show().unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let told = Rc::new(RefCell::new(Vec::new()));
        let (log, errors, weak) = (asked.clone(), told.clone(), ui.as_weak());
        let pages = PdfPages::with_renderer(
            runtime.handle(),
            Box::new(move |_, page, size| {
                log.lock().unwrap().push((page, size));
                Box::pin(async move {
                    if page == BROKEN {
                        Err("A broken page.".into())
                    } else {
                        Ok(fake(page, 40, size))
                    }
                })
            }),
            move |document| {
                let ui = weak.unwrap();
                ui.set_page(document.page);
                ui.set_pages(document.pages);
                ui.set_pages_width(document.width);
                ui.set_pages_height(document.height);
            },
            move |error| errors.borrow_mut().push(error),
        );
        // The macro makes a type of its own of the same sheet.
        ui.set_sheets(ModelRc::new(pages.sheets().map(|sheet: PdfSheet| {
            preview::PdfSheet {
                page: sheet.page,
                offset: sheet.offset,
                height: sheet.height,
                image: sheet.image,
            }
        })));
        let seen = Rc::new(Cell::new(view(0.0, 0.0, 0.0)));
        let (weak, last) = (Rc::downgrade(&pages), seen.clone());
        let display = window.clone();
        ui.on_view_pages(move |top, height, zoom, gap, chosen| {
            let view = Viewport {
                top,
                height,
                zoom,
                gap,
                density: display.scale_factor(),
            };
            last.set(view);
            weak.upgrade().unwrap().view(view, chosen);
        });
        Self {
            ui,
            window,
            pages,
            events,
            asked,
            told,
            seen,
            _runtime: runtime,
        }
    }

    fn draw(&self) -> Vec<slint::Rgb8Pixel> {
        let mut pixels = vec![slint::Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
        self.window.request_redraw();
        self.window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, WIDTH as usize);
        });
        pixels
    }

    /// Until nothing moves and nothing is being drawn any more.
    fn settle(&self) {
        let mut still = 0;
        for _ in 0..1_000 {
            let before = self.seen.get();
            slint::platform::update_timers_and_animations();
            self.draw();
            std::thread::sleep(Duration::from_millis(5));
            let mut came = false;
            while let Ok(event) = self.events.try_recv() {
                event();
                came = true;
            }
            let state = self.pages.state.borrow();
            let busy = came || state.drawing.is_some() || state.zooming;
            drop(state);
            still = if busy || self.seen.get() != before {
                0
            } else {
                still + 1
            };
            if still == 10 {
                self.whole();
                return;
            }
        }
        panic!("it never settled");
    }

    /// Few pages are held, each in view is, and all of them are drawn.
    fn whole(&self) {
        let state = self.pages.state.borrow();
        let Some(document) = &state.document else {
            assert_eq!(self.pages.sheets.row_count(), 0);
            return;
        };
        let sheets = self.pages.sheets.iter().collect::<Vec<_>>();
        let held = sheets.iter().map(|sheet| sheet.page as u32);
        assert!(held.eq(document.window.clone()));
        assert!(sheets.len() <= 5, "{} sheets", sheets.len());
        let in_view = document.layout.in_view(&self.seen.get());
        assert!(document.window.contains(in_view.start()));
        assert!(document.window.contains(in_view.end()));
        for sheet in &sheets {
            let drawn = sheet.image.size().width > 0;
            assert_eq!(drawn, sheet.page as u32 != BROKEN, "page {}", sheet.page);
        }
        assert!(document.drawn.len() <= sheets.len());
    }

    /// The page two thirds down the window, which shows pixel by pixel.
    fn unscaled(&self) -> u8 {
        let start = ((HEIGHT * 2 / 3) * WIDTH + WIDTH / 2) as usize;
        let row = &self.draw()[start..start + 40];
        for pair in row.windows(2) {
            assert_eq!((pair[0].r, pair[0].g), (pair[1].r, 100));
            let blue = [pair[0].b, pair[1].b];
            assert!(blue == [0, 200] || blue == [200, 0], "{row:?}");
        }
        row[0].r
    }

    fn click(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = slint::platform::PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            self.window.dispatch_event(event);
        }
        self.settle();
    }

    /// The buttons at the end of the toolbar.
    fn previous(&self) {
        // The page number between the buttons is about 80 px wide.
        let size = self.ui.get_button_size();
        for x in 0..12 {
            let before = self.ui.get_page();
            self.click(
                WIDTH as f32 - 11.0 - 1.5 * size - 40.0 - 8.0 * x as f32,
                5.0 + size / 2.0,
            );
            if self.ui.get_page() != before {
                return;
            }
        }
        panic!("no button for the previous page");
    }

    fn next(&self) {
        let size = self.ui.get_button_size();
        self.click(WIDTH as f32 - 11.0 - size / 2.0, 5.0 + size / 2.0);
    }

    fn wheel(&self, by: f32) {
        self.window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 400.0),
            delta_x: 0.0,
            delta_y: by,
        });
        self.settle();
    }

    fn key(&self, key: slint::platform::Key) {
        let text = SharedString::from(key);
        self.window
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.window
            .dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }

    /// Where page `page` starts in the document, as the preview shows it.
    fn start_of(&self, page: i32) -> f32 {
        let view = self.seen.get();
        let state = self.pages.state.borrow();
        let layout = &state.document.as_ref().unwrap().layout;
        page as f32 * view.gap + layout.offsets[page as usize] * view.zoom
    }

    fn asked(&self) -> Vec<(u32, Size)> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

#[test]
fn a_document_scrolls_from_one_page_to_the_next() {
    use slint::platform::Key;
    let reader = Reader::new();
    let ui = &reader.ui;
    reader.pages.open(Arc::new(Vec::new()), fake(0, 40, (4, 2)));
    ui.set_open(true);
    reader.settle();
    assert_eq!((ui.get_page(), ui.get_pages()), (0, 40));
    // Two pages fit the view. The one in view comes before the one after it.
    let fitted = reader.seen.get();
    let across = (1440.0 * fitted.zoom).round() as u32;
    let asked = reader.asked();
    assert_eq!(
        asked.iter().map(|page| page.0).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert!(asked.iter().all(|page| page.1.0 == across), "{asked:?}");
    assert_eq!(fitted.top, 0.0);
    assert!((0.5..0.55).contains(&fitted.zoom), "{fitted:?}");

    // The wheel goes on into the pages below, and they are on the screen.
    for _ in 0..6 {
        reader.wheel(-200.0);
    }
    let scrolled = reader.seen.get();
    assert!(scrolled.top > 1_000.0, "{scrolled:?}");
    let page = ui.get_page();
    assert!(page >= 2);
    let middle = reader.unscaled();
    assert!((page as u8 - 1..=page as u8 + 1).contains(&middle));
    for _ in 0..12 {
        reader.wheel(200.0);
    }
    assert_eq!((ui.get_page(), reader.seen.get().top), (0, 0.0));

    // The buttons go to the start of a page.
    for page in 1..=3 {
        reader.next();
        assert_eq!(ui.get_page(), page);
        assert!((reader.seen.get().top - reader.start_of(page)).abs() < 1.0);
    }
    reader.previous();
    assert_eq!(ui.get_page(), 2);
    assert!((reader.seen.get().top - reader.start_of(2)).abs() < 1.0);

    // Zooming keeps the place, and draws the pages sharper once they need it.
    reader.asked();
    let size = ui.get_button_size();
    let zoom_in = 11.0 + 2.0 * (size + 4.0) + 62.0 + 4.0 + size / 2.0;
    for _ in 0..4 {
        reader.click(zoom_in, 5.0 + size / 2.0);
    }
    let zoomed = reader.seen.get();
    assert!(zoomed.zoom > 1.0, "{zoomed:?}");
    assert_eq!(ui.get_page(), 2);
    let into = zoomed.top - reader.start_of(2);
    assert!((-40.0..40.0).contains(&into), "{into}");
    // No page is drawn twice at one zoom.
    let sharp = (1440.0 * zoomed.zoom).round() as u32;
    let asked = reader.asked();
    assert!(
        asked
            .iter()
            .any(|&(page, size)| page == 2 && size.0 == sharp)
    );
    let once = asked.iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(once.len(), asked.len(), "{asked:?}");
    assert_eq!(reader.unscaled(), 2);

    // The keys scroll as soon as the document is open. The last pages can't
    // reach the top, and the buttons still go through them one by one.
    reader.key(Key::PageDown);
    assert!(reader.seen.get().top > zoomed.top + 300.0);
    reader.key(Key::End);
    assert_eq!(ui.get_page(), 39);
    reader.next();
    assert_eq!(ui.get_page(), 39);
    for page in [38, 37] {
        reader.previous();
        assert_eq!(ui.get_page(), page);
    }
    reader.key(Key::Home);
    assert_eq!((ui.get_page(), reader.seen.get().top), (0, 0.0));

    // One page that can't be drawn is told of once, and the others go on.
    assert!(reader.told.borrow().is_empty());
    reader.key(Key::End);
    while ui.get_page() > BROKEN as i32 {
        reader.previous();
    }
    assert_eq!(*reader.told.borrow(), ["A broken page."]);
    reader.previous();
    assert_eq!(ui.get_page(), BROKEN as i32 - 1);

    // On a display at 125% pages show pixel by pixel as well, wherever the
    // wheel leaves them.
    let scale_factor = 1.25;
    reader
        .window
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    reader
        .window
        .set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    reader.settle();
    assert_eq!(reader.seen.get().density, scale_factor);
    for by in [-33.0, 27.5, 101.3] {
        reader.wheel(by);
        reader.unscaled();
    }

    // A page on its way when the preview closes doesn't come back into it.
    let there = Viewport {
        top: 0.0,
        ..reader.seen.get()
    };
    reader.pages.view(there, -1);
    assert!(reader.pages.state.borrow().drawing.is_some());
    ui.set_open(false);
    reader.pages.close();
    reader.settle();
    assert!(!reader.pages.is_open());
    assert_eq!((ui.get_page(), ui.get_pages()), (0, 0));
    assert_eq!(reader.told.borrow().len(), 1);
}
