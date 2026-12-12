//! A GUI-thread timer keeps native tray text current even when egui is hidden.
use shiyin_rs::{model::State, playback::Snapshot};
use std::{cell::RefCell, collections::BTreeMap, marker::PhantomData, rc::Rc};
use tokio::sync::watch;
use tray_icon::{TrayIcon, menu::MenuItem};

thread_local! {
    static STATUS: RefCell<BTreeMap<usize, Labels>> = const { RefCell::new(BTreeMap::new()) };
}
#[link(name = "user32")]
unsafe extern "system" {
    fn SetTimer(
        window: *mut std::ffi::c_void,
        id: usize,
        interval: u32,
        callback: Option<unsafe extern "system" fn(*mut std::ffi::c_void, u32, usize, u32)>,
    ) -> usize;
    fn KillTimer(window: *mut std::ffi::c_void, id: usize) -> i32;
}

pub struct Status {
    id: usize,
    // Native tray/menu objects and timer destruction belong to the GUI thread.
    _gui_thread: PhantomData<Rc<()>>,
}
struct Labels {
    tray: TrayIcon,
    header: MenuItem,
    toggle: MenuItem,
    playback: watch::Receiver<Snapshot>,
    state: State,
    tooltip: String,
}
impl Labels {
    fn update(&mut self) {
        let snap = self.playback.borrow();
        let caption = caption(&self.state, &snap);
        let header = shorten(&caption, 110).replace('&', "&&");
        if self.header.text() != header {
            self.header.set_text(header);
        }
        let tooltip = shorten(&format!("拾音 · Shiyin\n{caption}"), 127);
        if self.tooltip != tooltip {
            match self.tray.set_tooltip(Some(&tooltip)) {
                Ok(()) => self.tooltip = tooltip,
                Err(e) => tracing::warn!("Tray tooltip: {e}"),
            }
        }
        let l = self.state.language;
        let toggle = if snap.paused {
            l.text("继续", "Resume")
        } else if snap.active {
            l.text("暂停", "Pause")
        } else {
            l.text("播放", "Play")
        };
        if self.toggle.text() != toggle {
            self.toggle.set_text(toggle);
        }
    }
}
impl Status {
    pub fn start(
        tray: TrayIcon,
        header: MenuItem,
        toggle: MenuItem,
        playback: watch::Receiver<Snapshot>,
        state: State,
    ) -> anyhow::Result<Self> {
        let mut labels = Labels {
            tray,
            header,
            toggle,
            playback,
            state,
            tooltip: String::new(),
        };
        labels.update();
        let id = unsafe { SetTimer(std::ptr::null_mut(), 0, 300, Some(tick)) };
        anyhow::ensure!(id != 0, "Cannot start tray status timer");
        STATUS.with(|status| status.borrow_mut().insert(id, labels));
        Ok(Self {
            id,
            _gui_thread: PhantomData,
        })
    }
}
impl Drop for Status {
    fn drop(&mut self) {
        unsafe {
            KillTimer(std::ptr::null_mut(), self.id);
        }
        STATUS.with(|status| {
            status.borrow_mut().remove(&self.id);
        });
    }
}
unsafe extern "system" fn tick(_: *mut std::ffi::c_void, _: u32, id: usize, _: u32) {
    STATUS.with(|status| {
        if let Ok(mut status) = status.try_borrow_mut()
            && let Some(labels) = status.get_mut(&id)
        {
            labels.update();
        }
    });
}
fn caption(state: &State, snap: &Snapshot) -> String {
    let l = state.language;
    let Some(track) = &snap.current else {
        return l.text("还没有播放歌曲", "No track playing").into();
    };
    let status = if snap.paused {
        l.text("已暂停", "Paused")
    } else if snap.active {
        l.text("正在播放", "Now playing")
    } else {
        l.text("已停止", "Stopped")
    };
    let title = state.title(track);
    let artist = if track.artist.trim().is_empty() {
        String::new()
    } else {
        format!(" — {}", track.artist)
    };
    format!("{status}：{title}{artist}")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
// Windows notification tooltip limit is 127 UTF-16 code units, not UTF-8 bytes.
fn shorten(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text.into();
    }
    let mut result = String::new();
    let mut length = 0;
    for c in text.chars() {
        if length + c.len_utf16() >= limit {
            break;
        }
        result.push(c);
        length += c.len_utf16();
    }
    result.push('…');
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    use shiyin_rs::model::{Language, Track};
    #[test]
    fn current_song_state_and_custom_name() {
        let mut state = State::default();
        assert_eq!(caption(&state, &Snapshot::default()), "还没有播放歌曲");
        let mut snap = Snapshot {
            current: Some(Track {
                path: "song".into(),
                title: "Original".into(),
                artist: "Artist".into(),
                ..Default::default()
            }),
            active: true,
            ..Default::default()
        };
        state.names.insert("song".into(), "My song".into());
        assert_eq!(caption(&state, &snap), "正在播放：My song — Artist");
        state.language = Language::English;
        snap.paused = true;
        assert_eq!(caption(&state, &snap), "Paused：My song — Artist");
        snap.paused = false;
        snap.active = false;
        assert!(caption(&state, &snap).starts_with("Stopped"));
    }
    #[test]
    fn unicode_tooltips_fit_windows_buffer() {
        let text = "歌😀".repeat(100);
        let shortened = shorten(&text, 127);
        assert!(shortened.encode_utf16().count() <= 127);
        assert!(shortened.ends_with('…'));
        assert_eq!(shorten("A & B", 127), "A & B");
    }
}
