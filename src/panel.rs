//! The Dub panel: one bar over the game with Record, Save, Screenshot, Length, Sound, Voice
//! commands, Volume and Settings; most of the last ones open a small window below it. The commands stay the
//! engine; the panel only starts them. This file is the layout, the state and the drawing;
//! the window and the Ctrl+Alt+D combo live in `panel_window.rs`.

use std::time::Duration;

use crate::paint::{self, Align, Painter, Picture};

/// How many seconds Keep holds, so the most a save can give.
const KEPT: u64 = 120;

/// The bar; every measure below is a unit, 1 pixel at 100 %.
pub(crate) const PANEL_W: i32 = 662;
const PANEL_H: i32 = 72;
/// Voice commands, Volume and Settings open below the bar's right end.
const DROP_W: i32 = 320;
const DROP_X: i32 = PANEL_W - DROP_W;
const DROP_Y: i32 = 80;
/// The volume sliders: where the knob's middle is at 0, and how far it goes.
const SLIDE_X: i32 = DROP_X + 132;
const SLIDE_W: i32 = 130;

/// What is open below the bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Drop {
    Length,
    Voice,
    Volume,
    Settings,
    Save,
}

/// What a button does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Act {
    Record,
    Shot,
    /// Save the last this many seconds.
    Save(u64),
    /// Opens or closes what is below the bar; the window reads the volumes when they open.
    Open(Drop),
    Length(usize),
    Sound,
    /// Not a button: the clip recorder, which the window starts and stops with the game.
    Keep,
    /// Background recording starts and stops with the game, or not; the window remembers it.
    Auto,
    /// Background recording by hand, while `Auto` is off.
    Manual,
    /// Listening is on or off; the window starts and stops the listening thread.
    Voice,
    /// The mute button of one row, numbered as in `State::rows`.
    Mute(usize),
}

/// One button, in units.
#[derive(Clone, Copy)]
pub(crate) struct Button {
    pub act: Act,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Button {
    pub(crate) fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// The panel's buttons in Tab's order: the bar, then what is open below it.
pub(crate) fn items(s: &State) -> Vec<Button> {
    let bar = |act, x, w| Button { act, x, y: 6, w, h: 60 };
    let mut v = vec![
        bar(Act::Record, 6, 76),
        bar(Act::Open(Drop::Save), 82, 76),
        bar(Act::Shot, 158, 76),
        bar(Act::Open(Drop::Length), 248, 76),
        bar(Act::Sound, 324, 76),
        bar(Act::Open(Drop::Voice), 400, 104),
        bar(Act::Open(Drop::Volume), 504, 76),
        bar(Act::Open(Drop::Settings), 580, 76),
    ];
    let switch = |act, row| Button { act, x: DROP_X + 16, y: DROP_Y + 8 + 42 * row, w: 288, h: 42 };
    let line = |act, x, i: usize| Button { act, x, y: DROP_Y + 8 + 32 * i as i32, w: 128, h: 32 };
    match s.drop {
        Some(Drop::Length) => v.extend((0..LENGTHS.len()).map(|i| line(Act::Length(i), 222, i))),
        Some(Drop::Save) => v.extend(SAVES.iter().enumerate().map(|(i, save)| line(Act::Save(save.1), 56, i))),
        Some(Drop::Voice) => v.push(switch(Act::Voice, 0)),
        Some(Drop::Settings) => {
            v.push(switch(Act::Auto, 0));
            if !s.auto {
                v.push(switch(Act::Manual, 1));
            }
        }
        Some(Drop::Volume) => v.extend((0..shown_rows(s)).map(|i| Button {
            act: Act::Mute(i), x: DROP_X + 282, y: row_top(i) + 4, w: 28, h: 28,
        })),
        None => {}
    }
    v
}

/// What is open below the bar: x, y, width and height.
fn drop_box(s: &State) -> Option<(i32, i32, i32, i32)> {
    Some(match s.drop? {
        Drop::Length => (214, DROP_Y, 144, 112),
        Drop::Save => (48, DROP_Y, 144, 112),
        Drop::Voice => (DROP_X, DROP_Y, DROP_W, 180),
        Drop::Volume => (DROP_X, DROP_Y, DROP_W, 16 + 36 * shown_rows(s) as i32),
        Drop::Settings => (DROP_X, DROP_Y, DROP_W, if s.auto { 84 } else { 126 }),
    })
}

/// The button at a point.
pub(crate) fn hit(x: i32, y: i32, s: &State) -> Option<Act> {
    items(s).into_iter().find(|b| b.contains(x, y)).map(|b| b.act)
}

/// Is the point on the panel? The window is larger: it also holds the shadow.
pub(crate) fn inside(x: i32, y: i32, s: &State) -> bool {
    let on = |(l, t, w, h): (i32, i32, i32, i32)| x >= l && x < l + w && y >= t && y < t + h;
    on((0, 0, PANEL_W, PANEL_H)) || drop_box(s).is_some_and(on)
}

/// Save needs something kept, and the length of a running recording is settled.
fn usable(act: Act, s: &State) -> bool {
    match act {
        Act::Save(_) | Act::Open(Drop::Save) => s.keep,
        Act::Open(Drop::Length) => !s.recording,
        _ => true,
    }
}

/// Never more than 12 rows, or the panel would leave the screen.
fn shown_rows(s: &State) -> usize {
    s.rows.len().min(12)
}

fn row_top(i: usize) -> i32 {
    DROP_Y + 8 + 36 * i as i32
}

/// The volume a slider's x gives, clamped to 0 to 100.
/// Dragging uses it alone: the mouse may leave the row or the window.
pub(crate) fn volume_at(x: i32) -> i32 {
    ((x - SLIDE_X) * 100 / SLIDE_W).clamp(0, 100)
}

/// The slider under the point: the row it is on and the volume the x gives. The range is
/// wider than the way of the knob's middle, so the knob can be caught at both ends.
pub(crate) fn slider_at(x: i32, y: i32, s: &State) -> Option<(usize, i32)> {
    if s.drop != Some(Drop::Volume) || !(SLIDE_X - 10..=SLIDE_X + SLIDE_W + 10).contains(&x) {
        return None;
    }
    (0..shown_rows(s)).find(|&i| (row_top(i)..row_top(i) + 36).contains(&y)).map(|i| (i, volume_at(x)))
}

/// The panel's state.
#[derive(Default)]
pub(crate) struct State {
    pub recording: bool,
    /// How long the recording runs already, as the recording strip shows it.
    pub clock: String,
    pub length: usize,
    /// The length a spoken "record" asked for, only while that command is carried out;
    /// it goes before the button's, and the button stays as it was.
    pub said_length: Option<Option<u64>>,
    pub sound: bool,
    /// The clip recorder runs, so there is something to save.
    pub keep: bool,
    /// Background recording follows the game.
    pub auto: bool,
    /// It was turned on by hand.
    pub manual: bool,
    pub hover: Option<Act>,
    pub focus: Option<Act>,
    pub drop: Option<Drop>,
    /// Listening is on; the window starts and stops the thread with it. False at every
    /// start of Dub, never switched on by itself and not remembered.
    pub voice: bool,
    /// The rows of Volume: All sound first, then one per program; read with `audio::mixer`.
    pub rows: Vec<crate::audio::Row>,
}

impl State {
    pub(crate) fn new() -> State {
        State { length: 1, sound: true, auto: true, ..Default::default() }
    }
}

/// A list closes when its button can no longer be used: a recording started, or nothing is kept any more.
pub(crate) fn settle(s: &mut State) {
    if s.drop.is_some_and(|d| !usable(Act::Open(d), s)) {
        s.drop = None;
    }
}

/// A button was pressed. Record, Save and Shot return themselves, if they are usable; the
/// others change the state and return None.
pub(crate) fn press(s: &mut State, act: Act) -> Option<Act> {
    if !usable(act, s) {
        return None;
    }
    match act {
        Act::Record | Act::Save(_) | Act::Shot => return Some(act),
        Act::Open(d) => s.drop = if s.drop == Some(d) { None } else { Some(d) },
        Act::Length(i) => {
            s.length = i;
            s.drop = None;
        }
        Act::Sound => s.sound = !s.sound,
        Act::Voice => s.voice = !s.voice,
        Act::Auto => {
            s.auto = !s.auto;
            s.manual = false;
        }
        Act::Manual => s.manual = !s.manual,
        Act::Mute(i) => {
            // The state toggles here; the window applies it with `audio::set_row`.
            if let Some(row) = s.rows.get_mut(i) {
                row.muted = !row.muted;
            }
        }
        Act::Keep => {}
    }
    None
}

/// The engine's arguments for a pressed button; None is "the panel handles it itself".
/// `hwnd` is the handle of the window the panel chose when it opened.
pub(crate) fn command(act: Act, s: &State, hwnd: isize) -> Option<Vec<String>> {
    match act {
        Act::Record => {
            if s.recording {
                // The window sends the stop itself; there are no engine arguments.
                return None;
            }
            let mut v = vec!["record".to_string(), "--hwnd".to_string(), hwnd.to_string()];
            if let Some(sec) = seconds(s) {
                v.push("--seconds".to_string());
                v.push(sec.to_string());
            }
            if !s.sound {
                v.push("--no-audio".to_string());
            }
            Some(v)
        }
        Act::Save(secs) => {
            Some(vec!["clip".to_string(), "save".to_string(), "--seconds".to_string(), secs.to_string()])
        }
        Act::Shot => Some(vec!["screenshot".to_string(), "--hwnd".to_string(), hwnd.to_string()]),
        Act::Open(_) | Act::Length(_) | Act::Sound | Act::Keep | Act::Auto | Act::Manual | Act::Voice | Act::Mute(_) => None,
    }
}

/// The arguments that start the clip recorder on a window, or stop it.
pub(crate) fn keep_command(start_on: Option<isize>) -> Vec<String> {
    match start_on {
        Some(hwnd) => vec!["clip".to_string(), "start".to_string(), "--hwnd".to_string(), hwnd.to_string(),
                           "--buffer".to_string(), KEPT.to_string()],
        None => vec!["clip".to_string(), "stop".to_string()],
    }
}

/// The engine's last stderr line starts with `Error: `; the reason is what follows.
pub(crate) fn engine_reason(line: &str) -> &str {
    line.strip_prefix("Error: ").unwrap_or(line)
}

/// What the message window says when an engine ends; None is "nothing to say".
pub(crate) fn message(act: Act, error: Option<&str>) -> Option<String> {
    let reason = error.map(|line| engine_reason(line).to_string());
    match act {
        Act::Record => Some(reason.unwrap_or_else(|| "Recording saved".to_string())),
        Act::Save(_) => Some(reason.unwrap_or_else(|| "Clip saved".to_string())),
        Act::Shot => Some(reason.unwrap_or_else(|| "Screenshot saved".to_string())),
        // The window tells of a start itself, and a stop needs no word. Only a failure gets one.
        Act::Keep => reason,
        Act::Open(_) | Act::Length(_) | Act::Sound | Act::Auto | Act::Manual | Act::Voice | Act::Mute(_) => None,
    }
}

/// What a spoken word becomes, given what the engine is doing right now. `recording`
/// and `keep` are read fresh at the moment of the word, never from the last opening.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Spoken {
    /// Press the button, as if it were clicked.
    Press(Act),
    /// A plain answer, shown in place of a press.
    Tell(&'static str),
    /// Nothing happens.
    Nothing,
}

pub(crate) fn spoken(said: crate::voice::Said, recording: bool, keep: bool) -> Spoken {
    use crate::voice::Said;
    match said {
        // "Record" while recording would stop; the Stop word is that stop.
        Said::Record(_) | Said::HowLong if recording => Spoken::Nothing,
        Said::Record(Some(secs)) if secs > crate::record::MAX_SECONDS => Spoken::Tell("Dub records 5 minutes at most"),
        Said::Record(_) => Spoken::Press(Act::Record),
        Said::HowLong => Spoken::Tell("Say how long: “Dub, record 5 minutes”"),
        Said::Stop if recording => Spoken::Press(Act::Record),
        // Not recording: "stop" is the most common mishearing, so it does nothing.
        Said::Stop => Spoken::Nothing,
        // Save with nothing kept would do nothing at all, so the word says why.
        Said::Save(_) if !keep => Spoken::Tell("Background recording is not running"),
        Said::Save(secs) if secs > KEPT => Spoken::Tell("Dub keeps only the last 2 min"),
        Said::Save(secs) => Spoken::Press(Act::Save(secs)),
        // A shot needs nothing: it goes to the window in front.
        Said::Shot => Spoken::Press(Act::Shot),
    }
}

/// "Record" said twice in quick succession must not start two recordings while the
/// recording strip is still coming up: a spoken Record is ignored for 2 s after
/// another. A spoken Stop, Save or Shot is never too soon - "Dub, stop" right after
/// "Dub, record" must stop it.
pub(crate) fn too_soon(said: crate::voice::Said, since_last_record: Option<Duration>) -> bool {
    matches!(said, crate::voice::Said::Record(_))
        && since_last_record.is_some_and(|d| d < Duration::from_secs(2))
}

/// The button after or before the focused one in `items()`, round at the ends;
/// from None it is the first.
pub(crate) fn next(focus: Option<Act>, back: bool, s: &State) -> Act {
    let items = items(s);
    let n = items.len();
    match focus.and_then(|a| items.iter().position(|b| b.act == a)) {
        None => items[0].act,
        Some(i) => items[(i + if back { n - 1 } else { 1 }) % n].act,
    }
}

/// The last one is the most there is.
const LENGTHS: [(&str, u64); 3] = [("30 s", 30), ("1 min", 60), ("5 min", crate::record::MAX_SECONDS)];

/// What can be saved; the last one is everything kept.
const SAVES: [(&str, u64); 3] = [("Last 30 seconds", 30), ("Last minute", 60), ("Last 2 minutes", KEPT)];

/// What to say: the kinds of commands `model.rs` knows.
const WORDS: [(&str, &str); 5] = [
    ("“Dub, record 5 minutes”", "or until I stop"),
    ("“Dub, stop”", ""),
    ("“Dub, save that”", "last 30 seconds"),
    ("“Dub, save 1 minute”", "up to 2 minutes"),
    ("“Dub, screenshot”", ""),
];

/// The chosen recording length in seconds; None is "until I stop".
pub(crate) fn seconds(s: &State) -> Option<u64> {
    s.said_length.unwrap_or(Some(LENGTHS[s.length].1))
}

/// The word under a bar button.
fn label(act: Act, s: &State) -> &str {
    match act {
        Act::Record if s.recording => &s.clock,
        Act::Record => "Record",
        Act::Open(Drop::Save) => "Save clip",
        Act::Shot => "Screenshot",
        Act::Open(Drop::Length) => "Length",
        Act::Sound => if s.sound { "Sound on" } else { "Sound off" },
        Act::Open(Drop::Voice) => "Voice commands",
        Act::Open(Drop::Volume) => "Volume",
        Act::Open(Drop::Settings) => "Settings",
        _ => "",
    }
}

/// "deadlock.exe" is Deadlock to the one who plays it.
fn program(name: &str) -> String {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    // "iCloudPhotos" is written the way its maker wants it.
    if name.contains(char::is_uppercase) { name.to_string() } else { capital(name) }
}

/// The text with a capital first letter.
pub(crate) fn capital(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or(String::new(), |first| first.to_uppercase().chain(letters).collect())
}

/// Draw the panel as it is now.
pub(crate) fn picture(dpi: u32, s: &State) -> windows::core::Result<Picture> {
    let height = drop_box(s).map_or(PANEL_H, |(_, y, _, h)| y + h);
    paint::picture(PANEL_W, height, dpi, |p| draw(p, s))
}

fn draw(p: &Painter, s: &State) -> windows::core::Result<()> {
    p.surface(0.0, 0.0, PANEL_W as f32, PANEL_H as f32, 22.0)?;
    p.fill(240.0, 18.0, 1.0, 36.0, 0.0, paint::LINE)?;
    if let Some((x, y, w, h)) = drop_box(s) {
        p.surface(x as f32, y as f32, w as f32, h as f32, 18.0)?;
    }
    for b in &items(s) {
        let (x, y, w, h) = (b.x as f32, b.y as f32, b.w as f32, b.h as f32);
        let hover = s.hover == Some(b.act);
        let round = match b.act {
            Act::Length(_) | Act::Save(_) => {
                let name = match b.act {
                    Act::Length(i) => LENGTHS[i].0,
                    _ => SAVES.iter().find(|save| b.act == Act::Save(save.1)).map_or("", |save| save.0),
                };
                if hover {
                    p.fill(x, y, w, h, 10.0, paint::FILL)?;
                }
                p.text(name, x + 10.0, y, w - 20.0, h, 13.0, 400, paint::TEXT, Align::Left)?;
                if b.act == Act::Length(s.length) {
                    p.icon(paint::I_TICK, x + w - 26.0, y + 8.0, 2.0, paint::TEXT)?;
                }
                10.0
            }
            Act::Auto | Act::Manual => {
                if b.act == Act::Auto {
                    switch_row(p, b, "Automatic background recording", s.auto)?;
                } else {
                    switch_row(p, b, "Background recording", s.manual)?;
                }
                // One line under the last switch says how it ends.
                if s.auto || b.act == Act::Manual {
                    let note = if s.auto { "Starts and stops with your game" } else { "Until you turn it off or close the window" };
                    p.text(note, x, y + h, w, 18.0, 13.0, 400, paint::SOFT, Align::Left)?;
                }
                0.0
            }
            Act::Voice => {
                switch_row(p, b, "Voice commands", s.voice)?;
                for (i, (say, more)) in WORDS.iter().enumerate() {
                    let y = y + h + 24.0 * i as f32;
                    p.text(say, x, y, w, 18.0, 13.0, 400, paint::TEXT, Align::Left)?;
                    p.text(more, x, y, w, 18.0, 13.0, 400, paint::SOFT, Align::Right)?;
                }
                0.0
            }
            Act::Mute(i) => {
                let row = &s.rows[i];
                let top = row_top(i) as f32;
                let col = if row.muted { paint::OFF } else { paint::TEXT };
                p.text(&program(&row.name), DROP_X as f32 + 16.0, top, 96.0, 36.0, 13.0, 400, col, Align::Left)?;
                let (left, middle) = (SLIDE_X as f32 - 8.0, top + 18.0);
                let knob = SLIDE_X as f32 + (row.volume.clamp(0, 100) * SLIDE_W) as f32 / 100.0;
                p.fill(left, middle - 2.0, SLIDE_W as f32 + 16.0, 4.0, 2.0, paint::RAISED)?;
                if !row.muted {
                    p.fill(left, middle - 2.0, knob - left, 4.0, 2.0, paint::TEXT)?;
                }
                p.fill(knob - 8.0, middle - 8.0, 16.0, 16.0, 8.0, paint::WHITE)?;
                if hover {
                    p.fill(x, y, w, h, 14.0, paint::LINE)?;
                }
                let (icon, col) = if row.muted { (paint::I_MUTE, paint::OFF) } else { (paint::I_SOUND, paint::SOFT) };
                p.icon(icon, x + 4.0, y + 4.0, 1.75, col)?;
                14.0
            }
            _ => {
                bar_button(p, s, b, hover)?;
                16.0
            }
        };
        if s.focus == Some(b.act) {
            p.outline(x, y, w, h, round)?;
        }
    }
    Ok(())
}

/// A row with its name and a switch, green when it is on.
fn switch_row(p: &Painter, b: &Button, name: &str, on: bool) -> windows::core::Result<()> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.w as f32, b.h as f32);
    p.text(name, x, y, w - 52.0, h, 13.0, 400, paint::TEXT, Align::Left)?;
    p.fill(x + w - 40.0, y + 9.0, 40.0, 24.0, 12.0, if on { paint::GREEN } else { paint::RAISED })?;
    p.fill(x + w - if on { 22.0 } else { 38.0 }, y + 11.0, 20.0, 20.0, 10.0, paint::WHITE)
}

/// A button of the bar: its icon with the word under it.
fn bar_button(p: &Painter, s: &State, b: &Button, hover: bool) -> windows::core::Result<()> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.w as f32, b.h as f32);
    let usable = usable(b.act, s);
    if usable && (hover || matches!(b.act, Act::Open(d) if s.drop == Some(d))) {
        p.fill(x, y, w, h, 16.0, paint::FILL)?;
    }
    let col = if usable { paint::TEXT } else { paint::OFF };
    let middle = x + w / 2.0;
    // What can be on or off: green and white, or both grey.
    let switch = |on: bool| if on { (paint::GREEN, paint::TEXT) } else { (paint::SOFT, paint::SOFT) };
    let mut words = col;
    match b.act {
        Act::Record if s.recording => p.fill(middle - 8.0, 17.5, 16.0, 16.0, 4.0, paint::RED)?,
        Act::Record => p.fill(middle - 10.0, 15.5, 20.0, 20.0, 10.0, paint::RED)?,
        Act::Open(Drop::Save) => p.icon(paint::I_SAVE, middle - 11.0, 14.5, 1.75, col)?,
        Act::Shot => p.icon(paint::I_SHOT, middle - 11.0, 14.5, 1.75, col)?,
        Act::Open(Drop::Length) => {
            p.text(LENGTHS[s.length].0, x, 14.5, w, 22.0, 14.0, 600, col, Align::Centre)?
        }
        Act::Open(Drop::Volume) => p.icon(paint::I_MIX, middle - 10.0, 15.5, 1.75, col)?,
        Act::Open(Drop::Settings) => p.icon(paint::I_GEAR, middle - 10.0, 15.5, 1.75, col)?,
        Act::Sound | Act::Open(Drop::Voice) => {
            let (on, icon) = match b.act {
                Act::Sound => (s.sound, if s.sound { paint::I_SOUND } else { paint::I_MUTE }),
                _ => (s.voice, paint::I_MIC),
            };
            let (icon_col, word_col) = switch(on);
            p.icon(icon, middle - 10.0, 15.5, 1.75, icon_col)?;
            words = word_col;
        }
        _ => {}
    }
    p.text(label(b.act, s), x, 41.5, w, 16.0, 12.0, 400, words, Align::Centre)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, volume: i32, muted: bool) -> crate::audio::Row {
        crate::audio::Row { name: name.into(), volume, muted, pids: vec![1] }
    }

    fn opened(drop: Option<Drop>) -> State {
        State { drop, rows: vec![row("All sound", 50, false), row("deadlock.exe", 100, true)], ..State::new() }
    }

    const ALL: [Option<Drop>; 6] = [None, Some(Drop::Save), Some(Drop::Length), Some(Drop::Voice), Some(Drop::Volume), Some(Drop::Settings)];

    #[test]
    fn every_button_is_hit_in_its_middle_and_none_overlap() {
        for (drop, count) in ALL.into_iter().zip([8, 11, 11, 9, 10, 9]) {
            let s = opened(drop);
            let btns = items(&s);
            assert_eq!(btns.len(), count, "{drop:?}");
            for (i, a) in btns.iter().enumerate() {
                assert_eq!(hit(a.x + a.w / 2, a.y + a.h / 2, &s), Some(a.act), "middle of {:?}", a.act);
                for (x, y) in [(a.x, a.y), (a.x + a.w - 1, a.y + a.h - 1)] {
                    assert!(inside(x, y, &s), "{:?} is on the panel", a.act);
                }
                for b in &btns[i + 1..] {
                    let overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
                    assert!(!overlap, "{:?} and {:?} overlap", a.act, b.act);
                }
            }
        }
        // The shadow, and the gap between the bar and what is open below it, are not the panel.
        assert!(!inside(-3, 30, &opened(None)));
        assert!(!inside(400, 76, &opened(Some(Drop::Volume))));
        assert!(!inside(400, 90, &opened(None)));
    }

    #[test]
    fn save_needs_keep() {
        let mut s = State::new();
        press(&mut s, Act::Open(Drop::Save));
        assert_eq!((s.drop, press(&mut s, Act::Save(30))), (None, None));
        s.keep = true;
        press(&mut s, Act::Open(Drop::Save));
        assert_eq!(press(&mut s, Act::Save(30)), Some(Act::Save(30)));
        // The list stays while there is something to save, and closes when there is not.
        settle(&mut s);
        assert_eq!(s.drop, Some(Drop::Save));
        s.keep = false;
        settle(&mut s);
        assert_eq!(s.drop, None);
        // Dub can save everything the list offers.
        assert!(SAVES.iter().all(|save| save.1 <= KEPT));
    }

    #[test]
    fn one_thing_is_open_at_a_time() {
        let mut s = State::new();
        press(&mut s, Act::Open(Drop::Voice));
        press(&mut s, Act::Open(Drop::Length));
        assert_eq!(s.drop, Some(Drop::Length));
        // Choosing a length closes the list; the button itself closes it too.
        press(&mut s, Act::Length(3));
        assert_eq!((s.drop, s.length), (None, 3));
        press(&mut s, Act::Open(Drop::Volume));
        press(&mut s, Act::Open(Drop::Volume));
        assert_eq!(s.drop, None);
        // The length of a running recording cannot be changed.
        s.recording = true;
        press(&mut s, Act::Open(Drop::Length));
        assert_eq!(s.drop, None);
    }

    #[test]
    fn background_recording_by_hand_only_while_it_is_not_automatic() {
        let mut s = opened(Some(Drop::Settings));
        let by_hand = |s: &State| items(s).iter().any(|b| b.act == Act::Manual);
        assert!(s.auto && !by_hand(&s));
        press(&mut s, Act::Auto);
        assert!(!s.auto && !s.manual && by_hand(&s));
        press(&mut s, Act::Manual);
        assert!(s.manual && inside(DROP_X + 20, DROP_Y + 120, &s));
        // Automatic again: what was turned on by hand is not remembered.
        press(&mut s, Act::Auto);
        assert!(s.auto && !s.manual && !by_hand(&s));
    }

    #[test]
    fn the_length_button_sets_the_seconds() {
        let mut s = State::new();
        for (i, length) in [30, 60, 300].into_iter().enumerate() {
            press(&mut s, Act::Length(i));
            assert_eq!(seconds(&s), Some(length));
        }
    }

    #[test]
    fn the_picture_shows_the_state() {
        for dpi in [96u32, 120, 144] {
            let look = |s: &State| {
                let made = picture(dpi, s).unwrap();
                let (pixels, w) = (made.pixels().to_vec(), made.w);
                move |x: i32, y: i32| {
                    let at = |v: i32| ((v + paint::MARGIN) * dpi as i32 / 96) as usize;
                    pixels[at(y) * w as usize + at(x)]
                }
            };
            let solid = |col: u32| 0xff000000 | col;
            let at = look(&State::new());
            assert_eq!(at(12, 60), solid(paint::BG), "the bar at {dpi} dpi");
            assert_eq!(at(44, 25), solid(paint::RED), "the record dot at {dpi} dpi");
            // The corner is cut off: only shadow there, and nothing at the picture's edge.
            assert!(at(0, 0) >> 24 < 200, "a round corner at {dpi} dpi: {:x}", at(0, 0));
            assert_eq!(at(-44, -44), 0, "see-through at {dpi} dpi");

            // Under the mouse a button is lit, but not a Save that has nothing to save.
            let mut s = State::new();
            s.hover = Some(Act::Shot);
            assert_eq!(look(&s)(166, 30), solid(paint::FILL), "Screenshot under the mouse");
            s.hover = Some(Act::Open(Drop::Save));
            assert_eq!(look(&s)(90, 30), solid(paint::BG), "unusable Save under the mouse");

            // The switch is green when Voice listens.
            let mut s = opened(Some(Drop::Voice));
            assert_eq!(look(&s)(638, 109), solid(paint::RAISED), "switch off");
            s.voice = true;
            assert_eq!(look(&s)(612, 109), solid(paint::GREEN), "switch on");

            // The knob is at the volume; a muted row's line stays dark.
            let at = look(&opened(Some(Drop::Volume)));
            assert_eq!(at(SLIDE_X + 65, 106), solid(paint::WHITE), "knob at 50 %");
            assert_eq!(at(SLIDE_X + 20, 106), solid(paint::TEXT), "used line");
            assert_eq!(at(SLIDE_X + 100, 106), solid(paint::RAISED), "free line");
            assert_eq!(at(SLIDE_X + 20, 142), solid(paint::RAISED), "muted line");
        }
    }

    #[test]
    fn every_text_fits() {
        let width = |text: &str, size: f32, weight: i32| paint::text_width(text, size, weight).unwrap();
        let mut s = State::new();
        s.clock = "600:00".into();
        for recording in [false, true] {
            for sound in [false, true] {
                (s.recording, s.sound) = (recording, sound);
                for b in items(&s) {
                    let w = width(label(b.act, &s), 12.0, 400);
                    assert!(w > 0.0 && w <= b.w as f32 - 6.0, "{:?}: {w} in {}", b.act, b.w);
                }
            }
        }
        // A program without a name must not end the panel.
        assert_eq!(width("", 13.0, 400), 0.0);
        for (say, more) in WORDS {
            assert!(width(say, 13.0, 400) + width(more, 13.0, 400) < 280.0, "{say}");
        }
        for (name, _) in LENGTHS {
            assert!(width(name, 13.0, 400) < 90.0 && width(name, 14.0, 600) < 70.0, "{name}");
        }
    }

    #[test]
    fn a_program_is_shown_by_its_name() {
        assert_eq!(program("deadlock.exe"), "Deadlock");
        assert_eq!(program("All sound"), "All sound");
        assert_eq!(program("iCloudPhotos.exe"), "iCloudPhotos");
        assert_eq!(program(""), "");
    }

    #[test]
    fn a_drag_stays_on_its_row() {
        // The volume from the x alone, while dragging, and clamped far outside.
        for (x, volume) in [(0, 0), (65, 50), (130, 100), (-900, 0), (2000, 100)] {
            assert_eq!(volume_at(SLIDE_X + x), volume);
        }
    }

    #[test]
    fn the_slider_gives_the_volume() {
        let s = opened(Some(Drop::Volume));
        assert_eq!(slider_at(SLIDE_X, 106, &s), Some((0, 0)));
        assert_eq!(slider_at(SLIDE_X + 65, 142, &s), Some((1, 50)));
        // The knob can be caught at both ends.
        assert_eq!(slider_at(SLIDE_X - 8, 106, &s), Some((0, 0)));
        assert_eq!(slider_at(SLIDE_X + 138, 106, &s), Some((0, 100)));
        // Next to it, above the first row, below the last, and with Volume closed: nothing.
        assert_eq!(slider_at(SLIDE_X - 20, 106, &s), None);
        assert_eq!(slider_at(SLIDE_X, 84, &s), None);
        assert_eq!(slider_at(SLIDE_X, 164, &s), None);
        assert_eq!(slider_at(SLIDE_X, 106, &opened(Some(Drop::Voice))), None);
    }

    #[test]
    fn never_more_than_12_rows() {
        let mut s = opened(Some(Drop::Volume));
        s.rows = (0..20).map(|i| row(&format!("p{i}"), 50, false)).collect();
        assert_eq!(drop_box(&s).unwrap().3, 16 + 36 * 12);
        assert_eq!(items(&s).len(), 8 + 12);
    }

    #[test]
    fn tab_goes_round_both_ways() {
        let s = opened(Some(Drop::Volume));
        let last = Act::Mute(1);
        // From None it is the first, both ways.
        assert_eq!(next(None, false, &s), Act::Record);
        assert_eq!(next(None, true, &s), Act::Record);
        assert_eq!(next(Some(last), false, &s), Act::Record);
        assert_eq!(next(Some(Act::Record), true, &s), last);
        assert_eq!(next(Some(Act::Open(Drop::Settings)), false, &s), Act::Mute(0));
        assert_eq!(next(Some(Act::Mute(0)), true, &s), Act::Open(Drop::Settings));
    }

    #[test]
    fn the_engine_gets_the_right_arguments() {
        let mut s = State::new();
        // Record, not recording: the handle, the chosen length (1 = 60 s), audio on.
        assert_eq!(
            command(Act::Record, &s, 123),
            Some(vec!["record".to_string(), "--hwnd".to_string(), "123".to_string(),
                     "--seconds".to_string(), "60".to_string()])
        );
        // A spoken length goes before the button's and leaves the button alone.
        s.said_length = Some(Some(120));
        assert_eq!(command(Act::Record, &s, 123).unwrap()[4], "120");
        s.said_length = Some(None);
        assert_eq!(command(Act::Record, &s, 123).unwrap().len(), 3);
        s.said_length = None;
        assert_eq!(seconds(&s), Some(60));
        // "Until I stop" drops --seconds; Sound off adds --no-audio.
        s.said_length = Some(None);
        press(&mut s, Act::Sound);
        assert_eq!(
            command(Act::Record, &s, 123),
            Some(vec!["record".to_string(), "--hwnd".to_string(), "123".to_string(),
                     "--no-audio".to_string()])
        );
        // Record while recording: the window sends the stop, so no arguments.
        s.recording = true;
        assert_eq!(command(Act::Record, &s, 123), None);
        s.recording = false;
        // Save and Shot.
        assert_eq!(command(Act::Save(30), &s, 123).unwrap(), ["clip", "save", "--seconds", "30"]);
        assert_eq!(
            command(Act::Shot, &s, 123),
            Some(vec!["screenshot".to_string(), "--hwnd".to_string(), "123".to_string()])
        );
        // The clip recorder: started on a window, or stopped.
        assert_eq!(keep_command(Some(123)), ["clip", "start", "--hwnd", "123", "--buffer", "120"]);
        assert_eq!(keep_command(None), ["clip", "stop"]);
        // Length and Sound change the state only.
        assert_eq!(command(Act::Length(2), &s, 123), None);
        assert_eq!(command(Act::Sound, &s, 123), None);
    }

    #[test]
    fn a_finished_button_has_its_message() {
        // Record, Save and Shot say it when it went well, and the reason when it failed.
        assert_eq!(message(Act::Record, None).as_deref(), Some("Recording saved"));
        assert_eq!(
            message(Act::Record, Some("Error: the window was closed")).as_deref(),
            Some("the window was closed")
        );
        assert_eq!(message(Act::Save(30), None).as_deref(), Some("Clip saved"));
        assert_eq!(
            message(Act::Save(30), Some("Error: no answer from the clip recorder after 30 s")).as_deref(),
            Some("no answer from the clip recorder after 30 s")
        );
        assert_eq!(message(Act::Shot, None).as_deref(), Some("Screenshot saved"));
        assert_eq!(
            message(Act::Shot, Some("Error: the window is minimized")).as_deref(),
            Some("the window is minimized")
        );
        // Keep: nothing when it went well, the reason when it failed.
        assert_eq!(message(Act::Keep, None), None);
        assert_eq!(
            message(Act::Keep, Some("Error: the clip recorder is already running")).as_deref(),
            Some("the clip recorder is already running")
        );
        // Length and Sound never message.
        assert_eq!(message(Act::Length(1), None), None);
        assert_eq!(message(Act::Length(1), Some("Error: x")), None);
        assert_eq!(message(Act::Sound, None), None);
        assert_eq!(message(Act::Sound, Some("Error: x")), None);
        // What opens below the bar never messages either.
        assert_eq!(message(Act::Open(Drop::Volume), None), None);
        assert_eq!(message(Act::Mute(0), Some("Error: x")), None);
        // A line without the prefix is kept as it is.
        assert_eq!(message(Act::Record, Some("saved to disk")).as_deref(), Some("saved to disk"));
    }

    #[test]
    fn voice_is_off_at_the_start() {
        // False at every start of Dub: never switched on by itself, not remembered.
        let s = State::new();
        assert!(!s.voice);
    }

    #[test]
    fn a_word_becomes_a_press() {
        // Every word, in every state that changes what it does.
        use crate::voice::Said;
        // Record, not recording: press Record.
        assert_eq!(spoken(Said::Record(Some(300)), false, false), Spoken::Press(Act::Record));
        assert_eq!(spoken(Said::Record(None), false, false), Spoken::Press(Act::Record));
        // Longer than a recording can be: nothing starts, the answer says so.
        assert!(matches!(spoken(Said::Record(Some(301)), false, false), Spoken::Tell(_)));
        // Record without a length: nothing starts, the answer says what to add.
        assert!(matches!(spoken(Said::HowLong, false, false), Spoken::Tell(_)));
        assert_eq!(spoken(Said::HowLong, true, false), Spoken::Nothing);
        // Record, recording: nothing, the Stop word is that stop.
        assert_eq!(spoken(Said::Record(None), true, false), Spoken::Nothing);
        // Stop, recording: press Record, which is the stop.
        assert_eq!(spoken(Said::Stop, true, false), Spoken::Press(Act::Record));
        // Stop, not recording: nothing, the most common mishearing.
        assert_eq!(spoken(Said::Stop, false, false), Spoken::Nothing);
        // Save, keep on: press Save.
        assert_eq!(spoken(Said::Save(120), false, true), Spoken::Press(Act::Save(120)));
        // More than Keep holds: the word says so.
        assert_eq!(spoken(Said::Save(121), false, true), Spoken::Tell("Dub keeps only the last 2 min"));
        // Save, keep off: the word says why.
        assert_eq!(spoken(Said::Save(30), false, false), Spoken::Tell("Background recording is not running"));
        // Shot, always: press Shot.
        assert_eq!(spoken(Said::Shot, false, false), Spoken::Press(Act::Shot));
        assert_eq!(spoken(Said::Shot, true, true), Spoken::Press(Act::Shot));
    }

    #[test]
    fn a_quick_stop_is_not_too_soon() {
        use crate::voice::Said;
        use std::time::Duration;
        let soon = Duration::from_secs(1);
        let late = Duration::from_secs(3);
        // Record within 2 s of the last spoken Record is too soon; after it is not;
        // the first Record is not.
        assert!(too_soon(Said::Record(None), Some(soon)));
        assert!(!too_soon(Said::Record(None), Some(late)));
        assert!(!too_soon(Said::Record(None), None));
        // The other words are never too soon: "Dub, stop" right after "Dub, record"
        // must stop it.
        for said in [Said::Stop, Said::Save(30), Said::Shot] {
            assert!(!too_soon(said, Some(soon)));
            assert!(!too_soon(said, None));
        }
    }

    #[test]
    fn an_answer_goes_by_what_matters_first() {
        use crate::voice::Said;
        // While recording nothing is said, also not about a length that is too long.
        assert_eq!(spoken(Said::Record(Some(301)), true, true), Spoken::Nothing);
        assert_eq!(spoken(Said::Record(Some(60)), true, true), Spoken::Nothing);
        // Nothing kept comes before more than is kept.
        assert_eq!(spoken(Said::Save(121), false, false), Spoken::Tell("Background recording is not running"));
        // Saving goes on during a recording.
        assert_eq!(spoken(Said::Save(30), true, true), Spoken::Press(Act::Save(30)));
        assert_eq!(spoken(Said::Record(Some(301)), false, true), Spoken::Tell("Dub records 5 minutes at most"));
        assert_eq!(spoken(Said::HowLong, false, true), Spoken::Tell("Say how long: “Dub, record 5 minutes”"));
    }

    #[test]
    fn the_buttons_say_what_they_do() {
        let words = |s: &State| items(s).iter().map(|b| label(b.act, s).to_string()).collect::<Vec<_>>();
        let mut s = State::new();
        assert_eq!(words(&s), ["Record", "Save clip", "Screenshot", "Length", "Sound on", "Voice commands", "Volume", "Settings"]);
        (s.recording, s.clock, s.sound) = (true, "1:12".into(), false);
        assert_eq!(words(&s), ["1:12", "Save clip", "Screenshot", "Length", "Sound off", "Voice commands", "Volume", "Settings"]);
    }

    #[test]
    fn both_lists_light_up_and_the_chosen_length_has_a_tick() {
        for (drop, acts) in [
            (Drop::Length, [Act::Length(0), Act::Length(1), Act::Length(2)]),
            (Drop::Save, [Act::Save(30), Act::Save(60), Act::Save(120)]),
        ] {
            let s = State { drop: Some(drop), keep: true, length: 2, hover: Some(acts[1]), ..State::new() };
            let made = picture(96, &s).unwrap();
            let at = |x: i32, y: i32| made.pixels()[((y + paint::MARGIN) * made.w + x + paint::MARGIN) as usize];
            for (i, act) in acts.into_iter().enumerate() {
                let b = items(&s).into_iter().find(|b| b.act == act).unwrap();
                // Left of the text: only the line under the mouse is lit.
                let back = 0xff000000 | if i == 1 { paint::FILL } else { paint::BG };
                assert_eq!(at(b.x + 4, b.y + 16), back, "{act:?}");
                // The lowest point of the tick.
                let tick = at(b.x + b.w - 26 + 6, b.y + 8 + 11);
                if act == Act::Length(2) {
                    assert!(tick & 0xff > 0xb0, "the chosen length has its tick: {tick:x}");
                } else if drop == Drop::Length {
                    assert_eq!(tick, back, "no tick at {act:?}");
                }
            }
        }
        for (name, _) in SAVES {
            assert!(paint::text_width(name, 13.0, 400).unwrap() < 108.0, "{name}");
        }
    }
}
