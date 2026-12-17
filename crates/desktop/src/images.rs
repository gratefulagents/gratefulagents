//! Images: adding them to a message, and drawing them, small beside the text
//! and large when one is opened.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::Button;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::Image as Known;
use runner_core::picture::{self, MAX_IMAGES, Picture};

use crate::app::App;
use crate::theme;

/// The side of an image in the message box.
const SIDE: Pixels = px(56.);
/// How high an image in a conversation is, and how wide at most.
const HIGH: f32 = 96.;
const WIDE: f32 = 200.;
/// The least side of one, so that there is something to see and to click.
const LEAST: f32 = 48.;

/// An image of the message being written.
pub(crate) struct Attached {
    id: usize,
    name: SharedString,
    /// Itself and how it is drawn, once it has been read.
    ready: Option<(Picture, Small)>,
}

/// Something the user gives as an image.
pub(crate) enum Given {
    Copied(Vec<u8>),
    File(PathBuf),
}

/// An image as it is drawn small.
#[derive(Clone)]
pub enum Small {
    Loading,
    Ready(Arc<Image>),
    /// It is not there, or is damaged.
    Broken,
}

impl Small {
    /// `picture` as it fills `room`.
    pub async fn of(picture: Picture, room: Size<Pixels>) -> Result<Self> {
        // Twice as many pixels, for a screen that has them.
        let pixels = |side: Pixels| (f32::from(side) * 2.) as u32;
        let (width, height) = (pixels(room.width), pixels(room.height));
        let made = tokio::task::spawn_blocking(move || picture.thumbnail(width, height));
        let png = made.await??;
        Ok(Self::Ready(Arc::new(Image::from_bytes(
            ImageFormat::Png,
            png,
        ))))
    }

    /// Let go of what GPUI keeps to draw it.
    pub fn forget(self, cx: &mut gpui_kit::App) {
        if let Self::Ready(image) = self {
            image.remove_asset(cx);
        }
    }
}

/// How much room `image` gets in a conversation.
pub fn room(image: &Known) -> Size<Pixels> {
    let (width, height) = (image.width as f32, image.height as f32);
    let scale = (HIGH / height).min(1.);
    size(
        px((width * scale).round().clamp(LEAST, WIDE)),
        px((height * scale).round().clamp(LEAST, HIGH)),
    )
}

/// An image drawn small in `room`, to click on. One that is broken says so.
pub fn tile(
    id: impl Into<ElementId>,
    name: SharedString,
    small: &Small,
    room: Size<Pixels>,
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    const BROKEN: &str = "This image cannot be shown. Click to try again";
    let theme = cx.theme();
    let broken = matches!(small, Small::Broken);
    let name = if broken { BROKEN.into() } else { name };
    let shown = match small {
        Small::Loading => Spinner::new().xsmall().into_any_element(),
        Small::Broken => theme::icon(Extra::ImageOff, cx).into_any_element(),
        Small::Ready(image) => img(image.clone())
            .size_full()
            .rounded(theme.radius)
            .object_fit(ObjectFit::ScaleDown)
            .into_any_element(),
    };
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(name)
        .tab_index(0)
        // As our buttons: a click leaves the message box its focus, so that
        // typing goes on there once the image is closed.
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .when(broken, |this| {
            this.tooltip(|window, cx| Tooltip::new(BROKEN).build(window, cx))
        })
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(room.width)
        .h(room.height)
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
        .cursor_pointer()
        .hover(|this| this.border_color(theme.input))
        .focus_visible(|this| this.border_color(theme.ring))
        .child(shown)
}

/// Show the image large, once `picture` has it, until it is closed.
pub fn open(
    name: SharedString,
    known: &Known,
    picture: impl Future<Output = Result<Picture>> + Send + 'static,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let (width, height) = (known.width, known.height);
    let large = cx.new(|cx| Large::new(picture, cx));
    window.open_dialog(cx, move |dialog, window, cx| {
        let window = window.viewport_size();
        // What the dialog keeps clear around itself, its padding and title.
        let room = window - size(px(64.), px(104.));
        let shown = large_size(width, height, room);
        let about = format!("{width} × {height}");
        dialog
            .centered()
            .w(shown.width.max(px(280.)) + px(32.))
            .title(
                h_flex()
                    .gap_3()
                    .pr_6()
                    .text_sm()
                    .child(div().min_w_0().truncate().child(name.clone()))
                    .child(theme::note(cx).flex_none().child(about)),
            )
            .child(
                h_flex().w_full().justify_center().child(
                    div()
                        .flex_none()
                        .w(shown.width)
                        .h(shown.height)
                        .child(large.clone()),
                ),
            )
    });
}

/// How large an image of `width` by `height` is drawn: no larger than it is,
/// and so that it fits in `room`. One much longer than wide stays wide enough
/// to be read, and is scrolled.
fn large_size(width: u32, height: u32, room: Size<Pixels>) -> Size<Pixels> {
    let (width, height) = (width as f32, height as f32);
    let (wide, high) = (f32::from(room.width), f32::from(room.height));
    let fits = (wide / width).min(1.);
    let scale = match height > width * 2.5 {
        true => fits.min((480. / width).max(high / height)),
        false => fits.min(high / height),
    };
    size(px((width * scale).round()), px((height * scale).round()))
}

/// An image shown large.
struct Large {
    image: Small,
    _loading: Task<()>,
}

impl Large {
    fn new(
        picture: impl Future<Output = Result<Picture>> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        let picture = tokio::spawn(picture);
        let loading = cx.spawn(async move |this, cx| {
            let picture = picture.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.image = match picture {
                    Ok(picture) => Small::Ready(Arc::new(whole(&picture))),
                    Err(_) => Small::Broken,
                };
                cx.notify();
            })
            .ok();
        });
        cx.on_release(|this, cx| this.image.clone().forget(cx))
            .detach();
        Self {
            image: Small::Loading,
            _loading: loading,
        }
    }
}

impl Render for Large {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let radius = cx.theme().radius;
        let this = h_flex().size_full().justify_center();
        match &self.image {
            Small::Loading => this.child(Spinner::new().small()),
            Small::Broken => this.child(theme::note(cx).child("The image cannot be shown.")),
            Small::Ready(image) => this.child(img(image.clone()).size_full().rounded(radius)),
        }
    }
}

/// The images of `attached`, or none while one is still being read.
pub(crate) fn pictures(attached: &[Attached]) -> Option<Vec<Picture>> {
    let ready = |image: &Attached| image.ready.as_ref().map(|(picture, _)| picture.clone());
    attached.iter().map(ready).collect()
}

/// All of `picture`, for GPUI to draw.
fn whole(picture: &Picture) -> Image {
    let format = match picture.is_png() {
        true => ImageFormat::Png,
        false => ImageFormat::Jpeg,
    };
    Image::from_bytes(format, picture.bytes().to_vec())
}

impl App {
    /// Add images to the message, as many as it takes.
    pub(crate) fn attach(&mut self, mut given: Vec<Given>, cx: &mut Context<Self>) {
        let mut problems = Vec::new();
        let room = MAX_IMAGES - self.attached.len();
        if given.len() > room {
            problems.push(format!("A message takes no more than {MAX_IMAGES} images."));
            given.truncate(room);
        }
        self.error = (!problems.is_empty()).then(|| problems.join("\n").into());
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let first = NEXT.fetch_add(given.len(), Ordering::Relaxed);
        let images = given.iter().zip(first..).map(|(given, id)| Attached {
            id,
            name: given.name(),
            ready: None,
        });
        self.attached.extend(images);
        // One by one: reading each takes a lot of memory for a moment.
        cx.spawn(async move |this, cx| {
            for (given, id) in given.into_iter().zip(first..) {
                let name = given.name();
                let read = tokio::spawn(read(given)).await;
                let read = read.map_err(anyhow::Error::from).flatten();
                let shown = this.update(cx, |this, cx| {
                    match read {
                        Ok(ready) => {
                            // The user may have taken it out already, or
                            // turned to another run.
                            let mut attached = this.all_attached().flatten();
                            if let Some(attached) = attached.find(|image| image.id == id) {
                                attached.ready = Some(ready);
                            }
                        }
                        Err(error) => {
                            this.all_attached()
                                .for_each(|attached| attached.retain(|image| image.id != id));
                            problems.push(format!("{name} was not added: {error}."));
                            this.error = Some(problems.join("\n").into());
                        }
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Take in what was pasted if it is images, and say whether it was.
    pub(crate) fn paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let images = copied(item);
        if images.is_empty() {
            return false;
        }
        self.attach(images, cx);
        true
    }

    pub(crate) fn choose_images(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(chosen) = chosen.await else { return };
            this.update(cx, |this, cx| {
                if let Some(Some(files)) = this.done(chosen, cx) {
                    this.attach(files.into_iter().map(Given::File).collect(), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The images of the message, or none while one is still being read.
    pub(crate) fn pictures(&self) -> Option<Vec<Picture>> {
        pictures(&self.attached)
    }

    /// The images of the message, over its text.
    pub(crate) fn render_attached(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.attached.is_empty() {
            return None;
        }
        let images = self.attached.iter().map(|image| {
            let id = image.id;
            let small = image.ready.as_ref().map(|(_, small)| small);
            let small = small.unwrap_or(&Small::Loading);
            let remove = format!("Take out {}", image.name);
            div()
                .relative()
                .pt(px(6.))
                .pr(px(6.))
                .child(
                    tile(
                        ("attached", id),
                        image.name.clone(),
                        small,
                        size(SIDE, SIDE),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        // Typing goes on once it is closed.
                        cx.stop_propagation();
                        this.focus_again(window, cx);
                        this.open_attached(id, window, cx);
                    })),
                )
                .child(
                    div().absolute().top_0().right_0().child(
                        Button::new(("take-out", id))
                            .outline()
                            .size(px(18.))
                            .p_0()
                            .rounded(px(9.))
                            .bg(cx.theme().popover)
                            .accessibility_label(remove)
                            .child(Icon::new(IconName::Close).size(px(10.)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.attached.retain(|image| image.id != id);
                                cx.notify();
                            })),
                    ),
                )
        });
        Some(
            h_flex()
                .w_full()
                .flex_wrap()
                .gap(px(6.))
                .px_2()
                .children(images),
        )
    }

    fn open_attached(&self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let image = self.attached.iter().find(|image| image.id == id);
        if let Some(Attached {
            name,
            ready: Some((picture, _)),
            ..
        }) = image
        {
            let whole = picture.clone();
            let whole = async move { Ok(whole) };
            open(name.clone(), &picture.image, whole, window, cx);
        }
    }
}

impl Given {
    fn name(&self) -> SharedString {
        match self {
            Self::Copied(_) => "Pasted image".into(),
            Self::File(path) => crate::app::folder_name(path).into(),
        }
    }
}

async fn read(given: Given) -> Result<(Picture, Small)> {
    let bytes = match given {
        Given::Copied(bytes) => bytes,
        Given::File(path) => picture::read(&path).await?,
    };
    let (picture, _) = Picture::make(bytes).await?;
    let small = Small::of(picture.clone(), size(SIDE, SIDE)).await?;
    Ok((picture, small))
}

/// The images in `item`. Copied files that do not look like images are left
/// to be pasted as text, which is their paths.
fn copied(item: &ClipboardItem) -> Vec<Given> {
    let images = |entry: &ClipboardEntry| match entry {
        ClipboardEntry::Image(image) => vec![Given::Copied(image.bytes().to_vec())],
        ClipboardEntry::ExternalPaths(files) if files.paths().iter().all(|path| named(path)) => {
            files.paths().iter().cloned().map(Given::File).collect()
        }
        _ => Vec::new(),
    };
    item.entries.iter().flat_map(images).collect()
}

/// Whether `path` is named like an image.
fn named(path: &Path) -> bool {
    let kinds = [
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic",
    ];
    let kind = path.extension().unwrap_or_default().to_string_lossy();
    kinds.contains(&&*kind.to_lowercase())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::{
        ClipboardEntry, ClipboardItem, ExternalPaths, Image, ImageFormat, Pixels, Size, px, size,
    };
    use runner_core::event::Image as Known;

    use super::{Given, copied, large_size, room};

    fn sides(size: Size<Pixels>) -> (f32, f32) {
        (size.width.into(), size.height.into())
    }

    #[test]
    fn every_image_has_room_to_be_seen_and_clicked() {
        let room = |width, height| {
            sides(room(&Known {
                id: String::new(),
                width,
                height,
                bytes: 0,
            }))
        };
        assert_eq!(room(1280, 800), (154., 96.));
        assert_eq!(room(200, 2048), (48., 96.), "a very tall one");
        assert_eq!(room(2048, 100), (200., 96.), "a very wide one");
        assert_eq!(room(16, 16), (48., 48.), "an icon");
    }

    #[test]
    fn a_large_image_fits_unless_it_could_not_be_read() {
        let shown = |width, height, room: (f32, f32)| {
            sides(large_size(width, height, size(px(room.0), px(room.1))))
        };
        assert_eq!(shown(2000, 1000, (1000., 800.)), (1000., 500.));
        assert_eq!(shown(1000, 2000, (1000., 800.)), (400., 800.));
        assert_eq!(shown(16, 16, (1000., 800.)), (16., 16.));
        // Scrolled, for what is in it to be read.
        assert_eq!(shown(800, 2048, (1000., 800.)), (480., 1229.));
        assert_eq!(shown(800, 2048, (400., 300.)), (400., 1024.));
        assert_eq!(shown(100, 2048, (1000., 800.)), (100., 2048.));
    }

    #[test]
    fn images_are_taken_from_what_is_pasted_and_text_is_left() {
        let files = |names: &[&str]| ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(
                    names.iter().map(PathBuf::from).collect(),
                )),
                // macOS gives their paths as text as well.
                ClipboardEntry::String("a b".to_owned().into()),
            ],
        };
        assert_eq!(copied(&files(&["/a.png", "/b.JPG"])).len(), 2);
        assert!(copied(&files(&["/a.png", "/notes.md"])).is_empty());
        assert!(copied(&ClipboardItem::new_string("hi".into())).is_empty());
        let shot = Image::from_bytes(ImageFormat::Png, vec![1, 2]);
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::Image(shot)],
        };
        assert!(matches!(&copied(&item)[..], [Given::Copied(bytes)] if bytes == &[1, 2]));
    }
}
