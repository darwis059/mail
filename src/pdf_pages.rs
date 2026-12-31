//! The pages of a PDF preview, one below the other in one scroll area.
//!
//! The first page brings the sizes of all pages, so the whole document has its
//! height from the start. Only the pages in view and one on each side of them
//! have a sheet and a bitmap. The others are let go of, so a long document
//! takes about as much memory as a short one. Pages are drawn one at a time,
//! those in view first, with exactly the pixels they show at, so the screen
//! doesn't scale them. Zoomed in, those beside the view are drawn smaller.
use crate::PdfSheet;
use crate::documents::{DocumentFuture, run_request};
use crate::pdf_preview::{PAGE_EDGE, Page, bounded};
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    cell::RefCell, collections::BTreeMap, ops::RangeInclusive, rc::Rc, sync::Arc, time::Duration,
};

/// The width and height of a bitmap.
type Size = (u32, u32);

/// A page beside the view is as sharp as those in it up to this many pixels,
/// 16 MB, so scrolling at the usual zoom only brings sharp pages into view.
const BESIDE_PIXELS: u32 = 4_000_000;

/// How long the zoom has to stay before pages are drawn again for it. Until
/// then the bitmaps they have are scaled.
const ZOOM_SETTLES: Duration = Duration::from_millis(150);

type Renderer = Box<dyn Fn(Arc<Vec<u8>>, u32, Size) -> DocumentFuture<Page>>;

/// What the preview shows of the document, in logical pixels of its content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Viewport {
    pub top: f32,
    pub height: f32,
    pub zoom: f32,
    /// The room above the first page, between two pages and below the last.
    pub gap: f32,
    /// Device pixels in a logical pixel.
    pub density: f32,
}

/// The document as its toolbar and its scroll area know it, or all zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Shown {
    pub page: i32,
    pub pages: i32,
    /// The size of all pages at 100%, without the gaps.
    pub width: f32,
    pub height: f32,
}

/// Where the pages are at 100%. They are all as wide, so each fits the width
/// of the preview, whatever its own size and orientation.
struct Layout {
    width: f32,
    /// How much page there is above each page, and above the end.
    offsets: Vec<f32>,
}

impl Layout {
    /// `sizes` come from the file, so they can be anything. A page without a
    /// usable one has the shape of the first page, `first`.
    fn new(count: u32, sizes: &[(f32, f32)], first: (f32, f32)) -> Self {
        let shape = |(width, height): (f32, f32)| {
            let shape = height / width;
            (width > 0.0 && height > 0.0 && shape.is_finite()).then(|| shape.clamp(0.01, 100.0))
        };
        let usual = shape(first).unwrap_or(1.0);
        let shapes = (0..count as usize)
            .map(|page| sizes.get(page).copied().and_then(shape).unwrap_or(usual))
            .collect::<Vec<_>>();
        let width = shapes
            .iter()
            .map(|shape| PAGE_EDGE as f32 / shape.max(1.0))
            .fold(1.0, f32::max);
        let mut end = 0.0_f64;
        let mut offsets = vec![0.0];
        offsets.extend(shapes.iter().map(|shape| {
            end += f64::from(width * shape);
            end as f32
        }));
        Self { width, offsets }
    }

    fn count(&self) -> u32 {
        self.offsets.len() as u32 - 1
    }

    fn height(&self) -> f32 {
        self.offsets[self.offsets.len() - 1]
    }

    fn page_height(&self, page: u32) -> f32 {
        self.offsets[page as usize + 1] - self.offsets[page as usize]
    }

    /// The page at `y`. A gap belongs to the page below it.
    fn at(&self, y: f32, view: &Viewport) -> u32 {
        let (mut from, mut to) = (0, self.count() - 1);
        while from < to {
            let page = from + (to - from) / 2;
            let bottom = (page + 1) as f32 * view.gap + self.offsets[page as usize + 1] * view.zoom;
            if bottom > y {
                to = page;
            } else {
                from = page + 1;
            }
        }
        from
    }

    fn in_view(&self, view: &Viewport) -> RangeInclusive<u32> {
        self.at(view.top, view)..=self.at(view.top + view.height, view)
    }

    /// The page the toolbar names: the one in the middle, and the first or the
    /// last one at that end of the document.
    fn current(&self, view: &Viewport) -> u32 {
        let end = (self.count() + 1) as f32 * view.gap + self.height() * view.zoom;
        if view.top < 1.0 {
            0
        } else if view.top + view.height > end - 1.0 {
            self.count() - 1
        } else {
            self.at(view.top + view.height / 2.0, view)
        }
    }

    /// The bitmap that `page` needs to be as sharp as the screen, or a smaller
    /// one if it is only beside the view and that would be large.
    fn bitmap(&self, page: u32, view: &Viewport, in_view: bool) -> Size {
        let scale = view.zoom * view.density;
        let (width, height) = (
            (self.width * scale).round(),
            (self.page_height(page) * scale).round(),
        );
        let sharp = bounded(width, height);
        if in_view || sharp.0 * sharp.1 <= BESIDE_PIXELS {
            return sharp;
        }
        let smaller = PAGE_EDGE as f32 / width.max(height);
        bounded((width * smaller).round(), (height * smaller).round())
    }
}

struct Document {
    data: Arc<Vec<u8>>,
    layout: Layout,
    /// The pages with a sheet.
    window: RangeInclusive<u32>,
    page: u32,
    /// Bitmaps of pages in the window, with the size that was asked for.
    drawn: BTreeMap<u32, (Size, Image)>,
    /// Pages that couldn't be drawn, and at which size. One without any bitmap
    /// gets another try when it comes back, and one with a bitmap keeps that
    /// until it needs yet another size.
    failed: BTreeMap<u32, Size>,
    /// The page a button went to, and the scroll position it left. Near the end
    /// of a document that page can't reach the middle, and still is the one.
    chosen: Option<(u32, f32)>,
}

impl Document {
    fn sheet(&self, page: u32) -> PdfSheet {
        PdfSheet {
            page: page as i32,
            offset: self.layout.offsets[page as usize],
            height: self.layout.page_height(page),
            image: self
                .drawn
                .get(&page)
                .map(|(_, image)| image.clone())
                .unwrap_or_default(),
        }
    }

    fn shown(&self) -> Shown {
        Shown {
            page: self.page as i32,
            pages: self.layout.count() as i32,
            width: self.layout.width,
            height: self.layout.height(),
        }
    }

    /// The page to draw next, and how large. While the zoom changes, that is
    /// only one that has no bitmap yet.
    fn next(&self, view: &Viewport, zooming: bool) -> Option<(u32, Size)> {
        let in_view = self.layout.in_view(view);
        in_view
            .clone()
            .chain(self.window.clone())
            .filter(|page| self.window.contains(page))
            .map(|page| {
                let size = self.layout.bitmap(page, view, in_view.contains(&page));
                (page, size)
            })
            .find(|(page, size)| match self.drawn.get(page) {
                None => !self.failed.contains_key(page),
                Some((drawn, _)) => {
                    !zooming && drawn != size && self.failed.get(page) != Some(size)
                }
            })
    }
}

#[derive(Default)]
struct State {
    document: Option<Document>,
    /// Counts the documents, so that a page of an earlier one is told apart.
    revision: u64,
    viewport: Option<Viewport>,
    /// A page is being drawn. Dropping this stops it.
    drawing: Option<tokio::sync::oneshot::Sender<()>>,
    /// The zoom or the display's scale changed a moment ago.
    zooming: bool,
}

/// The document a preview shows. It lives on the UI thread.
pub(crate) struct PdfPages {
    runtime: tokio::runtime::Handle,
    render: Renderer,
    show: Box<dyn Fn(Shown)>,
    /// Says why a page stays empty.
    tell: Box<dyn Fn(String)>,
    sheets: Rc<VecModel<PdfSheet>>,
    state: RefCell<State>,
    zoomed: slint::Timer,
}

impl PdfPages {
    pub(crate) fn new(
        runtime: &tokio::runtime::Handle,
        show: impl Fn(Shown) + 'static,
        tell: impl Fn(String) + 'static,
    ) -> Rc<Self> {
        Self::with_renderer(
            runtime,
            Box::new(|data, page, size| Box::pin(crate::pdf_preview::render(data, page, size))),
            show,
            tell,
        )
    }

    fn with_renderer(
        runtime: &tokio::runtime::Handle,
        render: Renderer,
        show: impl Fn(Shown) + 'static,
        tell: impl Fn(String) + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            runtime: runtime.clone(),
            render,
            show: Box::new(show),
            tell: Box::new(tell),
            sheets: Rc::default(),
            state: RefCell::default(),
            zoomed: slint::Timer::default(),
        })
    }

    /// The pages near the view, for the preview to draw.
    pub(crate) fn sheets(&self) -> ModelRc<PdfSheet> {
        self.sheets.clone().into()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.state.borrow().document.is_some()
    }

    /// Shows the document in `data`, of which `page` is the first page.
    pub(crate) fn open(self: &Rc<Self>, data: Arc<Vec<u8>>, page: Page) {
        let first = (page.width as f32, page.height as f32);
        let document = Document {
            data,
            layout: Layout::new(page.count.max(1), &page.sizes, first),
            window: 0..=0,
            page: 0,
            drawn: BTreeMap::from([(page.index, ((page.width, page.height), bitmap(&page)))]),
            failed: BTreeMap::new(),
            chosen: None,
        };
        let shown = document.shown();
        let sheet = document.sheet(0);
        {
            let mut state = self.state.borrow_mut();
            state.revision += 1;
            state.drawing = None;
            state.document = Some(document);
        }
        self.sheets.set_vec(vec![sheet]);
        (self.show)(shown);
        self.update();
    }

    /// Lets go of the document and stops drawing it.
    pub(crate) fn close(&self) {
        self.zoomed.stop();
        {
            let mut state = self.state.borrow_mut();
            let revision = state.revision + 1;
            *state = State {
                revision,
                ..State::default()
            };
        }
        self.sheets.set_vec(Vec::new());
        (self.show)(Shown::default());
    }

    /// The preview was scrolled, zoomed or resized. `chosen` is the page a
    /// button went to, or negative.
    pub(crate) fn view(self: &Rc<Self>, view: Viewport, chosen: i32) {
        let usable = [view.top, view.height, view.zoom, view.gap, view.density]
            .into_iter()
            .all(f32::is_finite);
        if !usable || view.height <= 0.0 || view.zoom <= 0.0 {
            return;
        }
        let zoomed = {
            let mut state = self.state.borrow_mut();
            let before = state.viewport.replace(view);
            let zoomed = before
                .is_some_and(|before| (before.zoom, before.density) != (view.zoom, view.density));
            state.zooming |= zoomed;
            if let Some(document) = &mut state.document
                && let Ok(page) = u32::try_from(chosen)
                && page < document.layout.count()
            {
                document.chosen = Some((page, view.top));
            }
            zoomed
        };
        if zoomed {
            let pages = Rc::downgrade(self);
            self.zoomed
                .start(slint::TimerMode::SingleShot, ZOOM_SETTLES, move || {
                    if let Some(pages) = pages.upgrade() {
                        pages.state.borrow_mut().zooming = false;
                        pages.draw();
                    }
                });
        }
        self.update();
    }

    /// Moves the sheets along with the view and draws what is missing.
    fn update(self: &Rc<Self>) {
        let (sheets, shown) = {
            let mut state = self.state.borrow_mut();
            let State {
                document: Some(document),
                viewport: Some(view),
                ..
            } = &mut *state
            else {
                return;
            };
            document.chosen = document
                .chosen
                .filter(|(_, top)| (top - view.top).abs() < 1.0);
            let page = document
                .chosen
                .map_or_else(|| document.layout.current(view), |(page, _)| page);
            let shown = (page != document.page).then(|| {
                document.page = page;
                document.shown()
            });
            let in_view = document.layout.in_view(view);
            let last = document.layout.count() - 1;
            let window = in_view.start().saturating_sub(1)..=(in_view.end() + 1).min(last);
            let sheets = (window != document.window).then(|| {
                document.drawn.retain(|page, _| window.contains(page));
                document.failed.retain(|page, _| window.contains(page));
                document.window = window.clone();
                window.map(|page| document.sheet(page)).collect::<Vec<_>>()
            });
            (sheets, shown)
        };
        if let Some(sheets) = sheets {
            self.sheets.set_vec(sheets);
        }
        if let Some(shown) = shown {
            (self.show)(shown);
        }
        self.draw();
    }

    /// Draws the next missing page, unless one is being drawn.
    fn draw(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        if state.drawing.is_some() {
            return;
        }
        let revision = state.revision;
        let (Some(document), Some(view)) = (&state.document, &state.viewport) else {
            return;
        };
        let Some((page, size)) = document.next(view, state.zooming) else {
            return;
        };
        let render = (self.render)(document.data.clone(), page, size);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        state.drawing = Some(stop);
        drop(state);
        let request = Box::pin(async move {
            tokio::select! {
                biased;
                _ = stopped => Err(String::new()),
                page = render => page,
            }
        });
        let pages = Rc::downgrade(self);
        run_request(&self.runtime, request, move |result| {
            if let Some(pages) = pages.upgrade() {
                pages.drew(revision, page, size, result);
            }
        });
    }

    fn drew(self: &Rc<Self>, revision: u64, page: u32, size: Size, result: Result<Page, String>) {
        let (sheet, error) = {
            let mut state = self.state.borrow_mut();
            if state.revision != revision {
                return;
            }
            state.drawing = None;
            let Some(document) = &mut state.document else {
                return;
            };
            if !document.window.contains(&page) {
                (None, None)
            } else {
                match result {
                    Ok(drawn) => {
                        document.failed.remove(&page);
                        document.drawn.insert(page, (size, bitmap(&drawn)));
                        let row = (page - document.window.start()) as usize;
                        (Some((row, document.sheet(page))), None)
                    }
                    Err(error) => {
                        document.failed.insert(page, size);
                        // A page that only stays less sharp isn't told of.
                        let empty = !document.drawn.contains_key(&page);
                        (None, empty.then_some(error))
                    }
                }
            }
        };
        if let Some((row, sheet)) = sheet {
            self.sheets.set_row_data(row, sheet);
        }
        if let Some(error) = error {
            (self.tell)(error);
        }
        self.draw();
    }
}

fn bitmap(page: &Page) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &page.pixels,
        page.width,
        page.height,
    ))
}

#[cfg(test)]
#[path = "pdf_pages_tests.rs"]
mod tests;
