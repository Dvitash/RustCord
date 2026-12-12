//! OMP word completion for message boxes. Only accepted text enters TextEdit.

use eframe::egui::{self, text_edit::TextEditOutput, Color32, Event, FontId, Galley, Id, Key, Modifiers, TextEdit, Ui};
use omp_predict::{ngram, prose, Config, Query};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

const SAVE_INTERVAL: Duration = Duration::from_secs(30);

enum Request {
    Complete(Arc<Galley>, usize, mpsc::Sender<Option<String>>),
    Observe(String),
    Stop,
}

fn query(text: &str) -> Option<Query<'_>> {
    let word = prose::prose_words(text).pop()?;
    if word.end != text.len() {
        return None;
    }
    let (before, prefix) = text.split_at(word.start);
    // Discord channel references and a still-open inline code span.
    if before.ends_with('#') || before.rsplit('\n').next()?.matches('`').count() % 2 != 0 {
        return None;
    }
    let start = before.ceil_char_boundary(before.len().saturating_sub(2000));
    Some(Query { before: &before[start..], prefix })
}

// Neither restoring the web vocabulary nor compressing a snapshot should stall a frame.
fn run(ctx: egui::Context, state_dir: PathBuf, rx: mpsc::Receiver<Request>) {
    #[cfg(unix)]
    crate::cache::make_private(&state_dir);
    let config = Config { state_dir, ..Default::default() };
    let mut engine = match ngram::open(&config) {
        Ok(engine) => engine,
        Err(e) => {
            log::warn!("Cannot open word prediction: {e:#}");
            return;
        }
    };
    let mut dirty = false;
    let mut next_save = Instant::now();
    loop {
        let request = if dirty {
            rx.recv_timeout(next_save.saturating_duration_since(Instant::now()))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let mut stop = false;
        match request {
            Ok(Request::Complete(galley, end, reply)) => {
                let suffix = query(&galley.text()[..end]).and_then(|q| engine.complete(&q)).map(|s| s.suffix);
                if reply.send(suffix).is_ok() {
                    ctx.request_repaint();
                }
            }
            Ok(Request::Observe(text)) => {
                engine.observe(&text);
                dirty = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Request::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => stop = true,
        }
        if dirty && (stop || Instant::now() >= next_save) {
            match engine.persist() {
                Ok(()) => dirty = false,
                Err(e) => log::warn!("Cannot save word prediction: {e:#}"),
            }
            next_save = Instant::now() + SAVE_INTERVAL;
        }
        if stop {
            break;
        }
    }
}

/// Only the focused editor can have a hint. Dropping its receiver discards
/// late replies, even when the user switches channels mid-word.
struct Active {
    id: Id,
    galley: Arc<Galley>,
    caret: usize,
    pending: Option<mpsc::Receiver<Option<String>>>,
    suffix: String,
    provisional: bool,
}

impl Active {
    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(Some(suffix)) => self.suffix = suffix,
            Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {}
            Err(mpsc::TryRecvError::Empty) => return,
        }
        self.pending = None;
    }
}

pub struct Prediction {
    tx: mpsc::Sender<Request>,
    worker: Option<thread::JoinHandle<()>>,
    active: RefCell<Option<Active>>,
}

impl Drop for Prediction {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.tx.send(Request::Stop);
            let _ = worker.join();
        }
    }
}

impl Prediction {
    pub fn new(ctx: egui::Context, dir: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker = dir.map(|dir| thread::spawn(move || run(ctx, dir, rx)));
        Self { tx, worker, active: RefCell::default() }
    }

    pub fn observe(&self, text: &str) {
        let text = text.trim();
        if !text.is_empty() && !text.starts_with('/') {
            let _ = self.tx.send(Request::Observe(text.to_owned()));
        }
    }

    /// Replace the accept key with a normal text event so undo, cursor movement
    /// and typing notifications work exactly as if the suffix had been typed.
    pub fn input(&self, ui: &Ui, id: Id, text: &str) {
        let mut active = self.active.borrow_mut();
        let Some(a) = active.as_mut().filter(|a| a.id == id) else { return };
        if !ui.memory(|m| m.has_focus(id)) || a.galley.text() != text || ui.input(|i| i.pointer.any_pressed()) {
            *active = None;
            return;
        }
        if (a.suffix.is_empty() && !a.provisional) || ui.input(|i| i.events.is_empty()) {
            return;
        }
        let caret = TextEdit::load_state(ui.ctx(), id).and_then(|s| s.cursor.char_range());
        if !caret.is_some_and(|r| r.primary.index == a.caret && r.secondary.index == a.caret) {
            *active = None;
            return;
        }
        ui.input_mut(|i| handle_keys(&mut i.events, &mut a.suffix, &mut a.provisional));
    }

    pub fn paint(&self, ui: &Ui, out: &TextEditOutput, size: f32, color: Color32, escape: bool) {
        let id = out.response.id;
        if !out.response.has_focus() {
            return;
        }
        let mut active = self.active.borrow_mut();
        let range = out.cursor_range.filter(|r| r.is_empty() && !ui.input(|i| i.events.iter().any(|e| matches!(e, Event::Ime(_)))));
        if let Some(range) = range {
            let caret = range.primary.ccursor.index;
            if !active.as_ref().is_some_and(|a| a.id == id && a.caret == caret && a.galley.text() == out.galley.text()) {
                *active = Some(self.start(id, &out.galley, caret, active.take()));
            }
        } else {
            *active = None;
        }

        let mut visible = false;
        if let (Some(a), Some(range)) = (active.as_mut(), range) {
            a.poll();
            if !a.suffix.is_empty() {
                let cursor = out.galley.pos_from_cursor(&range.primary);
                let pos = out.galley_pos + cursor.left_center().to_vec2();
                let clip = out.text_clip_rect.intersect(ui.clip_rect());
                if clip.contains(pos) && pos.x + 4.0 < clip.right() {
                    ui.painter().with_clip_rect(clip).text(pos, egui::Align2::LEFT_CENTER, &a.suffix, FontId::proportional(size), color);
                    visible = true;
                } else {
                    a.suffix.clear();
                }
            }
        }
        // egui decides whether Tab moves focus before the next frame's widgets run.
        let filter = egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, tab: visible, escape };
        ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
    }

    fn start(&self, id: Id, galley: &Arc<Galley>, caret: usize, previous: Option<Active>) -> Active {
        let text = galley.text();
        let end = text.char_indices().nth(caret).map_or(text.len(), |(i, _)| i);
        let head = &text[..end];
        let mut a = Active { id, galley: galley.clone(), caret, pending: None, suffix: String::new(), provisional: false };
        if end != text.len() && !text[end..].starts_with('\n') {
            return a;
        }
        if let Some(old) = previous.filter(|a| a.id == id) {
            a.provisional = old.provisional && head.ends_with(' ');
            // Keep the visible remainder while the engine scores a longer prefix.
            if !old.suffix.is_empty() && old.caret < caret {
                let start = text.char_indices().nth(old.caret).map_or(text.len(), |(i, _)| i);
                if let Some(rest) = old.suffix.strip_prefix(&head[start..]) {
                    if old.galley.text().strip_prefix(&head[..start]) == Some(&text[end..]) {
                        a.suffix.push_str(rest);
                    }
                }
            }
        }
        if head.ends_with(prose::is_word_char) {
            let (reply, rx) = mpsc::channel();
            if self.tx.send(Request::Complete(galley.clone(), end, reply)).is_ok() {
                a.pending = Some(rx);
            }
        }
        a
    }
}

fn handle_keys(events: &mut Vec<Event>, suffix: &mut String, provisional: &mut bool) {
    for i in 0..events.len() {
        match &events[i] {
            Event::Key { key: key @ (Key::Tab | Key::ArrowRight), pressed: true, modifiers, .. }
                if modifiers.is_none() && !suffix.is_empty() =>
            {
                *provisional = *key == Key::Tab;
                if *provisional {
                    suffix.push(' ');
                }
                events[i] = Event::Text(std::mem::take(suffix));
            }
            Event::Text(s) if *provisional && s == " " => {
                *provisional = false;
                events.remove(i);
                break;
            }
            e if *provisional && (matches!(e, Event::Text(s) if s.len() == 1 && "-.,;:!?)]}".contains(s.as_str()))
                || matches!(e, Event::Key { key: Key::Enter, pressed: true, modifiers, .. } if modifiers.shift)) => {
                *provisional = false;
                events.insert(i, Event::Key { key: Key::Backspace, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
                break;
            }
            Event::Key { key: Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End | Key::Backspace | Key::Delete | Key::Enter | Key::Escape | Key::Tab, pressed: true, .. }
            | Event::Paste(_) | Event::Cut | Event::Ime(_) | Event::Text(_) => {
                *provisional = false;
                break;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_the_last_prose_word() {
        for text in ["@alex", "#general", ":wave", "https://example.com", "/find hello", "`some code", "```\nsome code", "two "] {
            assert!(query(text).is_none(), "{text}");
        }
        let q = query("déjà vu\nit isn'").unwrap();
        assert_eq!((q.before, q.prefix), ("déjà vu\nit ", "isn'"));
    }

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    #[test]
    fn accept_only_an_unmodified_key_and_replace_only_the_tab_space() {
        let mut hint = String::from("ning");
        let mut space = false;
        let mut events = vec![key(Key::ArrowRight, Modifiers::SHIFT)];
        handle_keys(&mut events, &mut hint, &mut space);
        assert_eq!(events, [key(Key::ArrowRight, Modifiers::SHIFT)]);
        let mut events = vec![key(Key::ArrowRight, Modifiers::NONE), Event::Text("!".into())];
        handle_keys(&mut events, &mut hint, &mut space);
        assert_eq!(events, [Event::Text("ning".into()), Event::Text("!".into())]);
        let mut events = vec![key(Key::Tab, Modifiers::NONE), Event::Text(" ".into())];
        handle_keys(&mut events, &mut "ning".into(), &mut space);
        assert_eq!(events, [Event::Text("ning ".into())]);
        let mut events = vec![key(Key::Tab, Modifiers::NONE)];
        handle_keys(&mut events, &mut "ning".into(), &mut space);
        let mut events = vec![Event::Text(",".into())];
        handle_keys(&mut events, &mut hint, &mut space);
        assert_eq!(events, [key(Key::Backspace, Modifiers::NONE), Event::Text(",".into())]);
    }
}
