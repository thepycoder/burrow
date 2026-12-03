//! Images in prompts and tool results. A transcript lists each message's
//! images (media types only): the bytes stay in the agent's session file,
//! and come from burrowd by message and index (`GetImage`), scaled down for
//! the conversation and whole for the viewer. A prompt's show as square
//! thumbnails; a tool result's (a screenshot, an image file Claude read)
//! as larger previews at their own shape. Files attached in the composer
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
/// Edge of an attachment's thumbnail in the composer, in points.
pub const CHIP_PT: f32 = 22.0;
/// Decoded images kept, at most; the oldest go first.
const KEEP: usize = 200;

/// Which image: thread, message uuid, index in the message, and whether
/// whole (the viewer) or a thumbnail.
pub type Key = (String, String, u32, bool);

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
    /// The image shown whole over everything.
    pub shown: Option<Key>,
    /// Bumped when a slot changes, so memoized messages draw again.
    pub generation: u64,
}

impl Images {
    /// The app's waker: a decoded image redraws the window.
    pub fn set_waker(&mut self, wake: rune::Waker) {
        self.cache = Some(rune::ImageCache::new(wake));
    }

    fn cache(&mut self) -> &rune::ImageCache {
        // Headless tests run no setup: decoding still works, unwatched.
        self.cache
            .get_or_insert_with(|| rune::ImageCache::new(std::sync::Arc::new(|| {})))
    }

    /// The images of `messages` (of `thread`) not asked for yet, as
    /// thumbnail (or, for tool results, preview) requests to send.
    pub fn missing<'a>(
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
                    let key = (thread.to_string(), m.uuid.clone(), i, false);
                    (!self.slots.contains_key(&key)).then(|| {
                        let msg = ClientMsg::GetImage {
                            thread: thread.to_string(),
                            message: m.uuid.clone(),
                            index: i,
                            max_px: Some(px),
                        };
                        (key, msg)
                    })
                })
            })
    }

    /// Request `req` asks for `key`.
    pub fn asked(&mut self, key: Key, req: u64) {
        self.slots.insert(key, Slot::Asked(req));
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
                let key = (thread.clone(), message.clone(), *index, max_px.is_none());
                if !matches!(self.slots.get(&key), Some(Slot::Asked(a)) if a == r) {
                    return false;
                }
                let slot = match base64::engine::general_purpose::STANDARD.decode(data) {
                    Ok(bytes) => Slot::Ready(self.cache().load(bytes)),
                    Err(_) => Slot::Failed,
                };
                self.slots.insert(key.clone(), slot);
                self.order.push_back(key);
                while self.order.len() > KEEP {
                    let old = self.order.pop_front().unwrap();
                    if self.shown.as_ref() != Some(&old) {
                        self.slots.remove(&old);
                    }
                }
                self.generation += 1;
                true
            }
            ServerEvent::Error { req: Some(r), .. } => {
                let key = self
                    .slots
                    .iter()
                    .find_map(|(k, s)| matches!(s, Slot::Asked(a) if a == r).then(|| k.clone()));
                let Some(key) = key else { return false };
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
