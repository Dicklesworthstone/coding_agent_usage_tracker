//! Event handling for the TUI dashboard.

use std::time::Duration;

use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};

/// TUI events.
#[derive(Debug, Clone)]
pub enum Event {
    /// Terminal tick event for refresh.
    Tick,
    /// Keyboard input.
    Key(KeyEvent),
    /// Mouse input.
    Mouse(event::MouseEvent),
    /// Terminal resize.
    Resize(u16, u16),
}

/// Event handler for the TUI.
pub struct EventHandler {
    /// Tick rate in milliseconds.
    tick_rate: Duration,
}

impl EventHandler {
    /// Create a new event handler with the given tick rate.
    #[must_use]
    pub const fn new(tick_rate_ms: u64) -> Self {
        Self {
            tick_rate: Duration::from_millis(tick_rate_ms),
        }
    }

    /// Poll for the next event with timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if event polling fails.
    pub fn next(&self) -> std::io::Result<Event> {
        if event::poll(self.tick_rate)? {
            match event::read()? {
                CrosstermEvent::Key(key) => Ok(Event::Key(key)),
                CrosstermEvent::Mouse(mouse) => Ok(Event::Mouse(mouse)),
                CrosstermEvent::Resize(w, h) => Ok(Event::Resize(w, h)),
                CrosstermEvent::FocusGained
                | CrosstermEvent::FocusLost
                | CrosstermEvent::Paste(_) => Ok(Event::Tick),
            }
        } else {
            Ok(Event::Tick)
        }
    }
}

/// Key action resulting from a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// Quit the application.
    Quit,
    /// Cancel a dialog, or quit when no dialog is open.
    Escape,
    /// Preview the selected saved account as caut's default.
    SwitchDefault,
    /// Explicitly confirm a pending default-selection preview.
    Confirm,
    /// Cancel a pending default-selection preview.
    Cancel,
    /// Refresh data immediately.
    Refresh,
    /// Navigate up.
    Up,
    /// Navigate down.
    Down,
    /// Navigate left.
    Left,
    /// Navigate right.
    Right,
    /// Select/enter.
    Select,
    /// Toggle help.
    Help,
    /// Show the next provider's saved accounts (daemon mode).
    NextProvider,
    /// Show the previous provider's saved accounts (daemon mode).
    PreviousProvider,
    /// Change account ordering (daemon mode).
    Sort,
    /// Show saved daily history for the selected daemon account.
    History,
    /// No action.
    None,
}

impl KeyAction {
    /// Parse a key event into an action.
    #[must_use]
    pub const fn from_key_event(key: KeyEvent) -> Self {
        if matches!(key.kind, KeyEventKind::Release) {
            return Self::None;
        }
        match key.code {
            KeyCode::Char('q') => Self::Quit,
            KeyCode::Esc => Self::Escape,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Self::Quit,
            KeyCode::Char('s') => Self::SwitchDefault,
            KeyCode::Char('y') if matches!(key.kind, KeyEventKind::Press) => Self::Confirm,
            KeyCode::Char('n') => Self::Cancel,
            KeyCode::Char('r') | KeyCode::F(5) => Self::Refresh,
            KeyCode::Up | KeyCode::Char('k') => Self::Up,
            KeyCode::Down | KeyCode::Char('j') => Self::Down,
            KeyCode::Left | KeyCode::Char('h') => Self::Left,
            KeyCode::Right | KeyCode::Char('l') => Self::Right,
            KeyCode::Enter | KeyCode::Char(' ') => Self::Select,
            KeyCode::Char('?') | KeyCode::F(1) => Self::Help,
            KeyCode::Tab => Self::NextProvider,
            KeyCode::BackTab => Self::PreviousProvider,
            KeyCode::Char('o') => Self::Sort,
            KeyCode::Char('H') => Self::History,
            _ => Self::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_shortcuts_ignore_key_release_events() {
        for (key, action) in [
            (KeyCode::Tab, KeyAction::NextProvider),
            (KeyCode::BackTab, KeyAction::PreviousProvider),
            (KeyCode::Char('o'), KeyAction::Sort),
            (KeyCode::Char('H'), KeyAction::History),
            (KeyCode::Char('s'), KeyAction::SwitchDefault),
            (KeyCode::Char('y'), KeyAction::Confirm),
            (KeyCode::Char('n'), KeyAction::Cancel),
            (KeyCode::Esc, KeyAction::Escape),
        ] {
            let mut event = KeyEvent::new(key, KeyModifiers::NONE);
            assert_eq!(KeyAction::from_key_event(event), action);
            event.kind = KeyEventKind::Release;
            assert_eq!(KeyAction::from_key_event(event), KeyAction::None);
        }
    }

    #[test]
    fn default_confirmation_requires_a_new_key_press() {
        let mut event = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(KeyAction::from_key_event(event), KeyAction::Confirm);
        event.kind = KeyEventKind::Repeat;
        assert_eq!(KeyAction::from_key_event(event), KeyAction::None);
    }
}
