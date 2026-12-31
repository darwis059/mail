//! The pages of a PDF preview, one below the other in one scroll area.
//!
//! The first page brings the sizes of all pages, so the whole document has its
//! height from the start. Only the pages in view and one on each side of them
//! have a sheet and a bitmap. The others are let go of, so a long document
//! takes about as much memory as a short one. Pages are drawn one at a time,
//! those in view first, and no sharper than their size on the screen needs.
use crate::PdfSheet;
use crate::documents::{DocumentFuture, run_request};
use crate::pdf_preview::{PAGE_EDGE, Page};
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
    rc::Rc,
    sync::Arc,
};

/// The zoom steps a page is drawn in, in percent of its natural size.
const RASTER_STEP: u32 = 50;
const MOST_RASTER: u32 = 200;

type Renderer = Box<dyn Fn(Arc<Vec<u8>>, u32, u32) -> DocumentFuture<Page>>;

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

    /// The zoom that draws `page` as sharp as the screen shows it.
    fn raster(&self, page: u32, view: &Viewport) -> u32 {
        let edge = self.width.max(self.page_height(page)) * view.zoom * view.density;
        let steps = (edge / PAGE_EDGE as f32 * 100.0 / RASTER_STEP as f32 - 0.01).ceil();
        (steps.max(1.0) as u32)
            .saturating_mul(RASTER_STEP)
            .min(MOST_RASTER)
    }
}

struct Document {
    data: Arc<Vec<u8>>,
    layout: Layout,
    /// The pages with a sheet.
    window: RangeInclusive<u32>,
    page: u32,
    /// Bitmaps of pages in the window, with the zoom they were drawn at.
    drawn: BTreeMap<u32, (u32, Image)>,
    /// Pages that couldn't be drawn. They get another try when they come back.
    failed: BTreeSet<u32>,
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

    /// The page to draw next, and how sharp.
    fn next(&self, view: &Viewport) -> Option<(u32, u32)> {
        self.layout
            .in_view(view)
            .chain(self.window.clone())
            .filter(|page| self.window.contains(page) && !self.failed.contains(page))
            .map(|page| (page, self.layout.raster(page, view)))
            .find(|(page, raster)| self.drawn.get(page).is_none_or(|(drawn, _)| drawn < raster))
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
}

impl PdfPages {
    pub(crate) fn new(
        runtime: &tokio::runtime::Handle,
        show: impl Fn(Shown) + 'static,
        tell: impl Fn(String) + 'static,
    ) -> Rc<Self> {
        Self::with_renderer(
            runtime,
            Box::new(|data, page, zoom| Box::pin(crate::pdf_preview::render(data, page, zoom))),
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
            drawn: BTreeMap::from([(page.index, (MOST_RASTER, bitmap(&page)))]),
            failed: BTreeSet::new(),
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
        {
            let mut state = self.state.borrow_mut();
            state.viewport = Some(view);
            if let Some(document) = &mut state.document
                && let Ok(page) = u32::try_from(chosen)
                && page < document.layout.count()
            {
                document.chosen = Some((page, view.top));
            }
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
                document.failed.retain(|page| window.contains(page));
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
        let Some((page, raster)) = document.next(view) else {
            return;
        };
        let render = (self.render)(document.data.clone(), page, raster);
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
                pages.drew(revision, page, raster, result);
            }
        });
    }

    fn drew(self: &Rc<Self>, revision: u64, page: u32, raster: u32, result: Result<Page, String>) {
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
                        document.drawn.insert(page, (raster, bitmap(&drawn)));
                        let row = (page - document.window.start()) as usize;
                        (Some((row, document.sheet(page))), None)
                    }
                    Err(error) => {
                        document.failed.insert(page);
                        (None, Some(error))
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
