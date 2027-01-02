//! Images in prompts, tool results and replies. A transcript lists each message's
//! images (media types only): the bytes stay in the agent's session file,
//! and come from burrowd by message and index (`GetImage`), scaled down for
//! the conversation and whole for the viewer. A prompt's show as square
//! thumbnails; a tool result's (a screenshot, an image file Claude read)
//! as larger previews at their own shape. An image file a message shows
//! with `![alt](path)` comes from the daemon's disk (`GetLinkedImage`) and
//! is drawn in the text. Files attached in the composer
//! show local thumbnails until they are sent.

use std::collections::{HashMap, VecDeque};

use base64::Engine;
use burrow_protocol::{ClientMsg, Message, MessageKind, ServerEvent};

/// Edge of a prompt's thumbnails, in points.
pub const THUMB_PT: f32 = 96.0;
/// Edge asked of the daemon for them, in pixels (sharp at 2×).
const THUMB_PX: u32 = 192;
/// Height a tool result's images show at, at most, in points.
pub const PREVIEW_PT: f32 = 180.0;
/// Width they show at, at most, in points.
pub const PREVIEW_MAX_W: f32 = 360.0;
/// Edge asked of the daemon for them, in pixels (sharp at 2×).
const PREVIEW_PX: u32 = 720;
/// Edge asked of the daemon for an image in the text, in pixels.
const LINKED_PX: u32 = 1440;
/// Height it shows at, at most, in points.
pub const LINKED_MAX_H: f32 = 480.0;
/// Edge of an attachment's thumbnail in the composer, in points.
pub const CHIP_PT: f32 = 22.0;
/// Decoded images kept, at most; the oldest go first.
const KEEP: usize = 200;
/// Of those, images in the text, which are larger.
const KEEP_LINKED: usize = 48;
/// A transparent pixel: holds the place of an image on its way, where
/// rune-kit would draw a broken-image icon.
const BLANK: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNgAAIAAAUAAen63NgAAAAASUVORK5CYII=";

/// An image of a message.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Pic {
    /// Its index in [`Message::images`].
    Index(u32),
    /// The path its text shows it by.
    Linked(String),
}

/// Which image: thread, message uuid, the image in the message, and whether
/// whole (the viewer) or a thumbnail.
pub type Key = (String, String, Pic, bool);

/// The request for `key`, scaled to `max_px` if given.
pub fn request(key: &Key, max_px: Option<u32>) -> ClientMsg {
    let (thread, message, pic, _) = key.clone();
    match pic {
        Pic::Index(index) => ClientMsg::GetImage {
            thread,
            message,
            index,
            max_px,
        },
        Pic::Linked(src) => ClientMsg::GetLinkedImage {
            thread,
            src,
            max_px,
        },
    }
}

enum Slot {
    /// Asked for with request `req`.
    Asked(u64),
    Ready(rune::Image),
    Failed,
}

#[derive(Default)]
pub struct Images {
    /// Decodes off the UI thread; its waker redraws when one is ready.
    cache: Option<rune::ImageCache>,
    slots: HashMap<Key, Slot>,
    /// Ready slots, oldest first.
    order: VecDeque<Key>,
    /// Files attached in the composer, by path.
    local: HashMap<String, Option<rune::Image>>,
    /// The images in the text of each message (by uuid) that has any.
    linked: HashMap<String, Vec<Key>>,
    /// Other local image files referenced by each message (links, inline code,
    /// bare paths) — shown in a preview strip below the message once loaded.
    referenced: HashMap<String, Vec<Key>>,
    /// Drawn for one on its way; there from the start (`set_waker`).
    pub blank: Option<rune::Image>,
    /// The image shown whole over everything.
    pub shown: Option<Key>,
    /// Bumped when a slot changes, so memoized messages draw again.
    pub generation: u64,
}

impl Images {
    /// The app's waker: a decoded image redraws the window.
    pub fn set_waker(&mut self, wake: rune::Waker) {
        self.cache = Some(rune::ImageCache::new(wake));
        let png = base64::engine::general_purpose::STANDARD.decode(BLANK);
        self.blank = png.ok().map(|b| self.cache().load(b));
    }

    fn cache(&mut self) -> &rune::ImageCache {
        // Headless tests run no setup: decoding still works, unwatched.
        self.cache
            .get_or_insert_with(|| rune::ImageCache::new(std::sync::Arc::new(|| {})))
    }

    /// The images of `messages` (of `thread`) not asked for yet, as
    /// thumbnail (or, for tool results, preview) requests to send. With
    /// `linked`, those in their text too.
    pub fn missing(
        &mut self,
        thread: &str,
        messages: &[Message],
        linked: bool,
    ) -> Vec<(Key, ClientMsg)> {
        let mut out: Vec<_> = self.attached(thread, messages).collect();
        if !linked {
            return out;
        }
        for m in messages {
            if m.kind != MessageKind::Text || m.uuid.starts_with(burrow_client::SEED) {
                continue;
            }
            let keys: Vec<Key> = burrow_client::locate::local_images(&m.markdown)
                .into_iter()
                .map(|src| (thread.to_string(), m.uuid.clone(), Pic::Linked(src), false))
                .collect();
            if !keys.is_empty() {
                for key in &keys {
                    if !self.slots.contains_key(key) {
                        out.push((key.clone(), request(key, Some(LINKED_PX))));
                    }
                }
                self.linked.insert(m.uuid.clone(), keys);
            }
            if m.role == burrow_protocol::Role::Assistant || m.images.is_empty() {
                let rkeys: Vec<Key> = burrow_client::locate::referenced_images(&m.markdown)
                    .into_iter()
                    .map(|src| (thread.to_string(), m.uuid.clone(), Pic::Linked(src), false))
                    .collect();
                if !rkeys.is_empty() {
                    for key in &rkeys {
                        if !self.slots.contains_key(key) {
                            out.push((key.clone(), request(key, Some(PREVIEW_PX))));
                        }
                    }
                    self.referenced.insert(m.uuid.clone(), rkeys);
                }
            }
        }
        out
    }

    /// Decoded referenced images of message `uuid`, in order. Missing or
    /// still-loading paths are omitted so prose paths never show broken frames.
    pub fn referenced_ready(&self, uuid: &str) -> Vec<(String, &rune::Image)> {
        let Some(keys) = self.referenced.get(uuid) else {
            return Vec::new();
        };
        keys.iter()
            .filter_map(|key| {
                let Pic::Linked(src) = &key.2 else {
                    return None;
                };
                match self.slots.get(key) {
                    Some(Slot::Ready(i)) if i.error().is_none() && i.size().is_some() => {
                        Some((src.clone(), i))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// The pictures for the images in the text of message `uuid`, by path:
    /// blank while on its way, missing when it can't be had.
    pub fn linked(&self, uuid: &str) -> HashMap<String, rune::Image> {
        let Some(keys) = self.linked.get(uuid) else {
            return HashMap::new();
        };
        keys.iter()
            .filter_map(|key| {
                let Pic::Linked(src) = &key.2 else {
                    return None;
                };
                let image = match self.slots.get(key) {
                    Some(Slot::Failed) => return None,
                    Some(Slot::Ready(i)) if i.error().is_some() => return None,
                    Some(Slot::Ready(i)) if i.size().is_some() => i,
                    _ => self.blank.as_ref()?,
                };
                Some((src.clone(), image.clone()))
            })
            .collect()
    }

    /// What [`Self::linked`] and [`Self::referenced_ready`] draw, for a memo's
    /// version: whether each image is there and its size, which is known only
    /// once it is decoded, after its bytes came.
    pub fn linked_version(&self, uuid: &str) -> Vec<(bool, Option<[u32; 2]>)> {
        let linked = self.linked.get(uuid).map(Vec::as_slice).unwrap_or(&[]);
        let referenced = self.referenced.get(uuid).map(Vec::as_slice).unwrap_or(&[]);
        linked
            .iter()
            .chain(referenced)
            .map(|k| match self.slots.get(k) {
                Some(Slot::Ready(i)) => (i.error().is_some(), i.size()),
                Some(Slot::Failed) => (true, None),
                _ => (false, None),
            })
            .collect()
    }

    fn attached<'a>(
        &'a self,
        thread: &'a str,
        messages: &'a [Message],
    ) -> impl Iterator<Item = (Key, ClientMsg)> + 'a {
        messages
            .iter()
            .filter(|m| !m.images.is_empty() && !m.uuid.starts_with(burrow_client::SEED))
            .flat_map(move |m| {
                let px = if matches!(m.kind, MessageKind::ToolResult { .. }) {
                    PREVIEW_PX
                } else {
                    THUMB_PX
                };
                (0..m.images.len() as u32).filter_map(move |i| {
                    let key = (thread.to_string(), m.uuid.clone(), Pic::Index(i), false);
                    (!self.slots.contains_key(&key)).then(|| {
                        let msg = request(&key, Some(px));
                        (key, msg)
                    })
                })
            })
    }

    /// Request `req` asks for `key`.
    pub fn asked(&mut self, key: Key, req: u64) {
        self.slots.insert(key, Slot::Asked(req));
    }

    fn asked_as(&self, req: u64) -> Option<Key> {
        self.slots
            .iter()
            .find_map(|(k, s)| matches!(s, Slot::Asked(a) if *a == req).then(|| k.clone()))
    }

    /// Whether `req` asks for an image in the text. One that can't be had
    /// shows as such in its place; that is no error of the app's.
    pub fn is_linked(&self, req: Option<u64>) -> bool {
        req.and_then(|r| self.asked_as(r))
            .is_some_and(|k| matches!(k.2, Pic::Linked(_)))
    }

    /// The bytes for `key` came.
    fn arrived(&mut self, key: Key, data: &str) {
        let slot = match base64::engine::general_purpose::STANDARD.decode(data) {
            Ok(bytes) => Slot::Ready(self.cache().load(bytes)),
            Err(_) => Slot::Failed,
        };
        self.slots.insert(key.clone(), slot);
        self.order.push_back(key);
        self.trim(KEEP, |_| true);
        self.trim(KEEP_LINKED, |k| matches!(k.2, Pic::Linked(_)));
        self.generation += 1;
    }

    /// Drops the oldest of the images `of` picks, beyond `keep`.
    fn trim(&mut self, keep: usize, of: impl Fn(&Key) -> bool) {
        let mut over = self
            .order
            .iter()
            .filter(|k| of(k))
            .count()
            .saturating_sub(keep);
        let (slots, shown) = (&mut self.slots, &self.shown);
        self.order.retain(|k| {
            if over == 0 || !of(k) {
                return true;
            }
            over -= 1;
            if shown.as_ref() != Some(k) {
                slots.remove(k);
            }
            false
        });
    }

    /// The daemon's answers; true when one of ours arrived.
    pub fn on_event(&mut self, ev: &ServerEvent) -> bool {
        match ev {
            ServerEvent::Image {
                req: Some(r),
                thread,
                message,
                index,
                max_px,
                data,
                ..
            } => {
                let pic = Pic::Index(*index);
                let key = (thread.clone(), message.clone(), pic, max_px.is_none());
                if !matches!(self.slots.get(&key), Some(Slot::Asked(a)) if a == r) {
                    return false;
                }
                self.arrived(key, data);
                true
            }
            ServerEvent::LinkedImage {
                req: Some(r), data, ..
            } => {
                let Some(key) = self.asked_as(*r) else {
                    return false;
                };
                self.arrived(key, data);
                true
            }
            ServerEvent::Error { req: Some(r), .. } => {
                let Some(key) = self.asked_as(*r) else {
                    return false;
                };
                self.slots.insert(key, Slot::Failed);
                self.generation += 1;
                true
            }
            // A new connection: what was asked on the old one is lost.
            ServerEvent::Snapshot { .. } => {
                self.slots.retain(|_, s| !matches!(s, Slot::Asked(_)));
                false
            }
            _ => false,
        }
    }

    /// Puts an image's bytes in `key` directly (demo scenes).
    pub fn insert(&mut self, key: Key, bytes: Vec<u8>) {
        let image = self.cache().load(bytes);
        self.slots.insert(key.clone(), Slot::Ready(image));
        self.order.push_back(key);
        self.generation += 1;
    }

    pub fn get(&self, key: &Key) -> Option<&rune::Image> {
        match self.slots.get(key) {
            Some(Slot::Ready(i)) => Some(i),
            _ => None,
        }
    }

    pub fn failed(&self, key: &Key) -> bool {
        matches!(self.slots.get(key), Some(Slot::Failed))
    }

    /// Whether `key` was asked for (or has arrived).
    pub fn has(&self, key: &Key) -> bool {
        self.slots.contains_key(key)
    }

    /// Reads an attached file for its composer thumbnail (images only).
    pub fn attach(&mut self, path: &str) {
        if self.local.contains_key(path) {
            return;
        }
        let image = burrow_protocol::image_type_of(path)
            .and_then(|_| std::fs::read(path).ok())
            .map(|bytes| self.cache().load_scaled(bytes, CHIP_PT * 2.0, 2.0));
        self.local.insert(path.to_string(), image);
    }

    /// A thumbnail for an attachment whose file isn't on this machine (an
    /// upload to a remote daemon): from the bytes sent.
    pub fn attach_bytes(&mut self, path: &str, bytes: Vec<u8>) {
        let image = burrow_protocol::image_type_of(path)
            .map(|_| self.cache().load_scaled(bytes, CHIP_PT * 2.0, 2.0));
        self.local.insert(path.to_string(), image);
    }

    /// Keeps the local thumbnails of `paths` only.
    pub fn keep_local(&mut self, paths: &[String]) {
        self.local.retain(|p, _| paths.contains(p));
    }

    pub fn local(&self, path: &str) -> Option<&rune::Image> {
        self.local.get(path)?.as_ref()
    }
}
