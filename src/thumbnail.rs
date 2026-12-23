//! Background thumbnail loader.
//!
//! Reading + decoding image files is done on a dedicated worker thread, never on
//! the desktop loop. A large photo merely takes a moment; an iCloud-offloaded
//! ("dataless") file or one on a stalled mount blocks the *worker* indefinitely
//! instead of freezing the whole desktop (that one thumbnail simply never
//! appears). The session queues paths and drains finished PNGs each frame.

use crate::apphost::wake::Wakers;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// A finished thumbnail: the source path plus the downscaled PNG and its size.
pub struct ThumbResult {
    pub path: PathBuf,
    pub png: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

/// Queues image paths and yields decoded thumbnails off-thread.
pub struct ThumbLoader {
    req: mpsc::Sender<(PathBuf, u32, u32, Wakers)>,
    res: mpsc::Receiver<ThumbResult>,
    requested: HashSet<PathBuf>,
    /// Woken after each finished thumbnail.
    wakers: Wakers,
}

impl Default for ThumbLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbLoader {
    pub fn new() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(PathBuf, u32, u32, Wakers)>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();
        std::thread::spawn(move || {
            // A blocking read here stalls only this worker, never the desktop loop.
            while let Ok((path, w, h, wakers)) = req_rx.recv() {
                if let Some(r) = load_thumb(&path, w, h) {
                    let _ = res_tx.send(r);
                    wakers.wake_all();
                }
            }
        });
        Self { req: req_tx, res: res_rx, requested: HashSet::new(), wakers: Wakers::default() }
    }

    /// Wake these threads after each thumbnail queued from now on.
    pub fn wake_on_finish(&mut self, wakers: &Wakers) {
        self.wakers = wakers.clone();
    }

    /// Queue `path` for thumbnailing at most once. Non-blocking.
    pub fn request(&mut self, path: PathBuf, w: u32, h: u32) {
        if self.requested.insert(path.clone()) {
            let _ = self.req.send((path, w, h, self.wakers.clone()));
        }
    }

    /// Collect any thumbnails finished since the last call. Non-blocking.
    pub fn drain(&self) -> Vec<ThumbResult> {
        let mut out = Vec::new();
        while let Ok(r) = self.res.try_recv() {
            out.push(r);
        }
        out
    }
}

fn load_thumb(path: &Path, w: u32, h: u32) -> Option<ThumbResult> {
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let thumb = img.thumbnail(w.max(1), h.max(1));
    let (tw, th) = (thumb.width(), thumb.height());
    let mut buf = std::io::Cursor::new(Vec::new());
    thumb.write_to(&mut buf, image::ImageFormat::Png).ok()?;
    Some(ThumbResult { path: path.to_path_buf(), png: buf.into_inner(), w: tw, h: th })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wait for the wake itself, not for a moment, so a slow machine cannot fail it.
    fn woken(waiter: &crate::apphost::wake::Waiter) -> bool {
        waiter.wait_until(std::time::Instant::now() + std::time::Duration::from_secs(10));
        waiter.is_set()
    }

    #[test]
    fn a_finished_thumbnail_wakes_the_desktop() {
        let file = std::env::temp_dir().join(format!("tuiui-thumb-wake-{}.png", std::process::id()));
        image::RgbImage::new(4, 4).save(&file).unwrap();
        let wakers = Wakers::default();
        let waiter = wakers.register();
        waiter.clear();
        let mut loader = ThumbLoader::new();
        loader.wake_on_finish(&wakers);
        loader.request(file.clone(), 2, 2);
        assert!(woken(&waiter));
        assert_eq!(loader.drain().len(), 1, "woken before the thumbnail was there");
        let _ = std::fs::remove_file(&file);
    }
}
