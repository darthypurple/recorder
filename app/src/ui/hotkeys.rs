//! Hotkeys: combos are stored as strings like "Ctrl+Shift+R" and handled
//! while the window is focused.

use egui::{Key, Modifiers};
use recorder_core::Hotkeys;

use super::RecorderApp;
use crate::engine::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    ToggleRecording,
    ToggleStreaming,
    PauseRecording,
    SaveReplay,
    Screenshot,
    Transition,
    MuteAll,
}

impl HotkeyAction {
    /// Whether this action is offered (streaming is hidden while recording-only).
    pub fn enabled(&self) -> bool {
        super::STREAMING_ENABLED || *self != HotkeyAction::ToggleStreaming
    }

    pub const ALL: [HotkeyAction; 7] = [
        HotkeyAction::ToggleRecording,
        HotkeyAction::ToggleStreaming,
        HotkeyAction::PauseRecording,
        HotkeyAction::SaveReplay,
        HotkeyAction::Screenshot,
        HotkeyAction::Transition,
        HotkeyAction::MuteAll,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            HotkeyAction::ToggleRecording => "Start/Stop Recording",
            HotkeyAction::ToggleStreaming => "Start/Stop Streaming",
            HotkeyAction::PauseRecording => "Pause/Resume Recording",
            HotkeyAction::SaveReplay => "Save Replay",
            HotkeyAction::Screenshot => "Screenshot",
            HotkeyAction::Transition => "Transition (Studio Mode)",
            HotkeyAction::MuteAll => "Mute/Unmute All",
        }
    }

    pub fn binding<'a>(&self, h: &'a mut Hotkeys) -> &'a mut String {
        match self {
            HotkeyAction::ToggleRecording => &mut h.toggle_recording,
            HotkeyAction::ToggleStreaming => &mut h.toggle_streaming,
            HotkeyAction::PauseRecording => &mut h.pause_recording,
            HotkeyAction::SaveReplay => &mut h.save_replay,
            HotkeyAction::Screenshot => &mut h.screenshot,
            HotkeyAction::Transition => &mut h.transition,
            HotkeyAction::MuteAll => &mut h.mute_all,
        }
    }
}

/// Is this key usable as the main key of a combo (not a bare modifier)?
pub fn combo_string(mods: Modifiers, key: Key) -> String {
    let mut s = String::new();
    if mods.ctrl || (mods.command && !mods.mac_cmd) {
        s.push_str("Ctrl+");
    }
    if mods.mac_cmd {
        s.push_str("Cmd+");
    }
    if mods.alt {
        s.push_str("Alt+");
    }
    if mods.shift {
        s.push_str("Shift+");
    }
    s.push_str(key.name());
    s
}

/// Key presses (combo strings) that happened this frame.
pub fn pressed_combos(ctx: &egui::Context) -> Vec<String> {
    ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => Some(combo_string(*modifiers, *key)),
                _ => None,
            })
            .collect()
    })
}

impl RecorderApp {
    pub fn handle_hotkeys(&mut self, ctx: &egui::Context) {
        // While capturing a new binding in settings, don't trigger actions.
        if self
            .settings_dialog
            .as_ref()
            .is_some_and(|d| d.capture.is_some())
        {
            return;
        }
        // Undo / redo when not typing.
        let typing = ctx.egui_wants_keyboard_input();
        if !typing {
            let (undo, redo) = ctx.input_mut(|i| {
                let undo = i.consume_key(Modifiers::COMMAND, Key::Z);
                let redo = i.consume_key(Modifiers::COMMAND, Key::Y)
                    || i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
                (undo, redo)
            });
            if undo {
                self.undo();
            }
            if redo {
                self.redo();
            }
        }
        let combos = pressed_combos(ctx);
        if combos.is_empty() {
            return;
        }
        let mut hk = self.settings.hotkeys.clone();
        for combo in combos {
            // Plain keys only fire when no text field has focus.
            let has_modifier = combo.contains('+');
            if typing && !has_modifier {
                continue;
            }
            for action in HotkeyAction::ALL.into_iter().filter(HotkeyAction::enabled) {
                let b = action.binding(&mut hk);
                if !b.is_empty() && b.eq_ignore_ascii_case(&combo) {
                    self.run_hotkey(action);
                }
            }
        }
    }

    fn run_hotkey(&mut self, action: HotkeyAction) {
        log::debug!("hotkey: {action:?}");
        match action {
            HotkeyAction::ToggleRecording => self.toggle_recording(),
            HotkeyAction::ToggleStreaming => self.toggle_streaming(),
            HotkeyAction::PauseRecording => self.toggle_pause(),
            HotkeyAction::SaveReplay => self.save_replay(),
            HotkeyAction::Screenshot => self.engine.send(Command::Screenshot),
            HotkeyAction::Transition => self.do_transition(),
            HotkeyAction::MuteAll => {
                let any_unmuted = self.collection.mixer.iter().any(|m| !m.muted);
                for m in &mut self.collection.mixer {
                    m.muted = any_unmuted;
                }
            }
        }
    }
}
