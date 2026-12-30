use super::{Root, color};
use crate::net::{PDF_LIMIT, Request};
use dc_state::Attachment;
use gpui::{
    AnyElement, Context, FontWeight, Image, ImageFormat, IntoElement, deferred, div, img,
    prelude::*, px,
};
use std::sync::{Arc, mpsc};
use tokio::sync::oneshot;

pub(super) fn is_pdf(file: &Attachment) -> bool {
    cfg!(windows)
        && (file.filename.to_ascii_lowercase().ends_with(".pdf")
            || file.content_type.as_deref().is_some_and(|t| {
                t.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/pdf")
            }))
}

struct Page {
    image: Arc<Image>,
    aspect: f32,
    count: u32,
}
type Render = (u32, oneshot::Sender<Result<Page, String>>);

pub(super) struct Viewer {
    session: Arc<()>,
    file: Attachment,
    worker: mpsc::Sender<Render>,
    page: Option<Page>,
    index: u32,
    zoom: u32,
    loading: bool,
    error: Option<String>,
    scroll: gpui::ScrollHandle,
}

#[cfg(windows)]
mod native {
    use super::*;
    use pdf_windows::{
        Data::Pdf::{PdfDocument, PdfPageRenderOptions},
        Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream},
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        core::Result,
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: constructed only after successful initialization on this worker thread.
            unsafe { RoUninitialize() }
        }
    }

    fn load(bytes: &[u8]) -> Result<PdfDocument> {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream)?;
        writer.WriteBytes(bytes)?;
        writer.StoreAsync()?.get()?;
        writer.DetachStream()?;
        stream.Seek(0)?;
        PdfDocument::LoadFromStreamAsync(&stream)?.get()
    }

    fn render(doc: &PdfDocument, index: u32) -> Result<Page> {
        let count = doc.PageCount()?;
        let page = doc.GetPage(index)?;
        let size = page.Size()?;
        let aspect = size.Width / size.Height;
        if !aspect.is_finite() || aspect <= 0. {
            return Err(pdf_windows::core::Error::from_hresult(
                pdf_windows::core::HRESULT(0x80070057u32 as i32),
            ));
        }
        let output = InMemoryRandomAccessStream::new()?;
        let options = PdfPageRenderOptions::new()?;
        let scale = 2400. / size.Width.max(size.Height);
        options.SetDestinationWidth((size.Width * scale).round().clamp(1., 2400.) as u32)?;
        options.SetDestinationHeight((size.Height * scale).round().clamp(1., 2400.) as u32)?;
        page.RenderWithOptionsToStreamAsync(&output, &options)?
            .get()?;
        page.Close()?;
        let reader = DataReader::CreateDataReader(&output.GetInputStreamAt(0)?)?;
        let len = output.Size()?.min(32 * 1024 * 1024) as u32;
        let read = reader.LoadAsync(len)?.get()?;
        let mut png = vec![0; read as usize];
        reader.ReadBytes(&mut png)?;
        Ok(Page {
            image: Arc::new(Image::from_bytes(ImageFormat::Png, png)),
            aspect,
            count,
        })
    }

    // The document and its streams live on one MTA thread until the viewer drops its sender.
    pub(super) fn run(bytes: Vec<u8>, requests: mpsc::Receiver<Render>) {
        // SAFETY: this is a dedicated fresh thread. Apartment drops after the document.
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
            return;
        }
        let _apartment = Apartment;
        let doc = load(&bytes);
        drop(bytes);
        for (index, reply) in requests {
            let page = match &doc {
                Ok(doc) => {
                    render(doc, index).map_err(|_| "This page could not be rendered.".to_owned())
                }
                Err(_) => {
                    Err("Cannot open this PDF. It may be password protected or damaged.".to_owned())
                }
            };
            if reply.send(page).is_err() {
                break;
            }
        }
    }

    #[test]
    fn renders_two_pages_in_memory() {
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for object in [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 600] /Resources << >> >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 300] /Resources << >> >>",
        ] {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", offsets.len()));
        }
        let xref = pdf.len();
        pdf.push_str("xref\n0 5\n0000000000 65535 f \n");
        for pos in offsets {
            pdf.push_str(&format!("{pos:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || run(pdf.into_bytes(), rx));
        for (index, aspect) in [(0, 0.5), (1, 2.)] {
            let (answer, result) = oneshot::channel();
            tx.send((index, answer)).unwrap();
            let page = result.blocking_recv().unwrap().unwrap();
            assert_eq!(page.count, 2);
            assert_eq!(page.aspect, aspect);
            assert!(page.image.bytes.starts_with(b"\x89PNG"));
        }
        drop(tx);
        worker.join().unwrap();
    }
}

impl Root {
    pub(super) fn open_pdf_preview(&mut self, file: Attachment, cx: &mut Context<Self>) {
        let (worker, requests) = mpsc::channel();
        let too_large = file.size > PDF_LIMIT as u64;
        self.pdf_preview = Some(Viewer {
            session: Arc::new(()),
            file: file.clone(),
            worker,
            page: None,
            index: 0,
            zoom: 100,
            loading: false,
            error: too_large.then(|| "Preview limit is 64 MiB.".to_owned()),
            scroll: gpui::ScrollHandle::new(),
        });
        cx.notify();
        if too_large {
            return;
        }
        let (result, bytes) = oneshot::channel();
        let _ = self.requests.send(Request::PreviewPdf {
            url: file.url,
            result,
        });
        cx.spawn(async move |_, _| {
            let loaded = bytes
                .await
                .unwrap_or_else(|_| Err("PDF preview unavailable.".to_owned()));
            match loaded {
                Ok(bytes)
                    if bytes.len() <= PDF_LIMIT
                        && bytes[..bytes.len().min(1024)]
                            .windows(5)
                            .any(|w| w == b"%PDF-") =>
                {
                    #[cfg(windows)]
                    let _ = std::thread::Builder::new()
                        .name("pdf-preview".into())
                        .spawn(move || native::run(bytes, requests));
                }
                other => {
                    let reason = other
                        .err()
                        .unwrap_or_else(|| "This attachment is not a readable PDF.".into());
                    if let Ok((_, result)) = requests.try_recv() {
                        let _ = result.send(Err(reason));
                    }
                }
            }
        })
        .detach();
        self.pdf_page(0, cx);
    }

    fn pdf_page(&mut self, index: u32, cx: &mut Context<Self>) {
        let Some(viewer) = self.pdf_preview.as_mut() else {
            return;
        };
        if viewer.loading || viewer.page.as_ref().is_some_and(|p| index >= p.count) {
            return;
        }
        viewer.loading = true;
        viewer.error = None;
        viewer.scroll = gpui::ScrollHandle::new();
        let (answer, result) = oneshot::channel();
        let _ = viewer.worker.send((index, answer));
        let id = viewer.file.id;
        let token = viewer.session.clone();
        cx.spawn(async move |this, cx| {
            let rendered = result
                .await
                .unwrap_or_else(|_| Err("PDF preview unavailable.".to_owned()));
            let _ = this.update(cx, |this, cx| {
                if let Some(viewer) = this.pdf_preview.as_mut()
                    && viewer.file.id == id
                    && Arc::ptr_eq(&viewer.session, &token)
                {
                    viewer.loading = false;
                    match rendered {
                        Ok(page) => {
                            viewer.page = Some(page);
                            viewer.index = index;
                        }
                        Err(reason) => viewer.error = Some(reason),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn pdf_preview_layer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = self.pdf_preview.as_ref()?;
        let index = view.index;
        let pages = view.page.as_ref().map_or(0, |p| p.count);
        let zoom = view.zoom;
        let file = view.file.clone();
        let width = (self.viewport.0 - 40.).clamp(280., 1160.);
        let height = (self.viewport.1 - 40.).max(240.);
        let control = |id: &'static str, label: &'static str, enabled: bool| {
            div()
                .id(id)
                .flex_none()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(super::theme_radii().sm_or(6.)))
                .bg(color("--background-mod-subtle"))
                .text_size(px(14.))
                .when(enabled, |b| {
                    b.cursor_pointer()
                        .hover(|b| b.bg(color("--background-mod-strong")))
                })
                .when(!enabled, |b| b.opacity(0.4))
                .child(label)
        };
        let content = if view.loading {
            div().p(px(28.)).child("Loading PDF…").into_any_element()
        } else if let Some(error) = &view.error {
            div().p(px(28.)).child(error.clone()).into_any_element()
        } else if let Some(page) = &view.page {
            let w = (width - 40.).min((height - 136.) * page.aspect) * zoom as f32 / 100.;
            let h = w / page.aspect;
            div()
                .id("pdf-page")
                .size_full()
                .overflow_scroll()
                .track_scroll(&view.scroll)
                .child(
                    div()
                        .min_w_full()
                        .min_h_full()
                        .w(px(w + 24.))
                        .h(px(h + 24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(img(page.image.clone()).w(px(w)).h(px(h)).flex_none()),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };
        Some(
            deferred(
                div()
                    .id("pdf-layer")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(color("--background-scrim"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pdf_preview = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .id("pdf-window")
                            .occlude()
                            .w(px(width))
                            .h(px(height))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .bg(color("--background-base-lower"))
                            .border_1()
                            .border_color(color("--border-subtle"))
                            .text_color(color("--text-strong"))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .p(px(10.))
                                    .flex_none()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_ellipsis()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .font_weight(FontWeight(600.))
                                            .child(file.display_name()),
                                    )
                                    .child(control("pdf-save", "Save", true).on_click(cx.listener(
                                        move |this, _, _, cx| this.download_attachment(&file, cx),
                                    )))
                                    .child(control("pdf-close", "Close", true).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.pdf_preview = None;
                                            cx.notify();
                                        }),
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .overflow_hidden()
                                    .bg(color("--background-base-lowest"))
                                    .child(content),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(8.))
                                    .p(px(8.))
                                    .child(
                                        control("pdf-prev", "Prev", !view.loading && index > 0)
                                            .when(index > 0, |b| {
                                                b.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pdf_page(index.saturating_sub(1), cx)
                                                }))
                                            }),
                                    )
                                    .child(if pages > 0 {
                                        format!("{} / {pages}", index + 1)
                                    } else {
                                        "—".to_owned()
                                    })
                                    .child(
                                        control(
                                            "pdf-next",
                                            "Next",
                                            !view.loading && index + 1 < pages,
                                        )
                                        .when(
                                            index + 1 < pages,
                                            |b| {
                                                b.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pdf_page(index + 1, cx)
                                                }))
                                            },
                                        ),
                                    )
                                    .child(control("pdf-minus", "−", zoom > 50).on_click(
                                        cx.listener(|this, _, _, cx| this.pdf_zoom(-25, cx)),
                                    ))
                                    .child(format!("{zoom}%"))
                                    .child(control("pdf-plus", "+", zoom < 300).on_click(
                                        cx.listener(|this, _, _, cx| this.pdf_zoom(25, cx)),
                                    ))
                                    .child(control("pdf-fit", "Fit", true).on_click(
                                        cx.listener(|this, _, _, cx| this.pdf_zoom(0, cx)),
                                    )),
                            ),
                    ),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }

    fn pdf_zoom(&mut self, step: i32, cx: &mut Context<Self>) {
        if let Some(view) = self.pdf_preview.as_mut() {
            view.zoom = if step == 0 {
                100
            } else {
                (view.zoom as i32 + step).clamp(50, 300) as u32
            };
            if step == 0 {
                view.scroll.set_offset(Default::default());
            }
            cx.notify();
        }
    }
}

#[cfg(windows)]
#[test]
fn detects_pdf_cards_from_discord_attachments() {
    for (url, name, mime, expected) in [
        (
            "https://cdn.discordapp.com/attachments/1/2/file.PDF",
            "file.PDF",
            "application/octet-stream",
            true,
        ),
        (
            "https://cdn.discordapp.com/attachments/1/2",
            "handout",
            "application/pdf; version=1.7",
            true,
        ),
        ("https://cdn.discordapp.com/attachments/1/3", "file.pdf.zip", "application/zip", false),
    ] {
        let file = Attachment::from_value(&serde_json::json!({
            "id":"2", "filename":name, "content_type":mime, "url":url, "size":123
        }))
        .unwrap();
        assert_eq!(is_pdf(&file), expected);
    }
}
