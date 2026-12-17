//! The computer actions as CDP input events on a session's page.

use std::time::Duration;

use super::commands::{InsertText, KeyEvent, MouseEvent};
use super::keys::{self, DomKey};
use super::session::{ActionError, BrowserSession};
use crate::types::io::{ComputerAction, ComputerMouseButton, ComputerPoint};

/// How long a `wait` action waits.
const WAIT_ACTION: Duration = Duration::from_secs(1);

impl BrowserSession {
    pub(super) async fn perform(&self, action: &ComputerAction) -> Result<(), ActionError> {
        match action {
            ComputerAction::Click { button, x, y, keys } => {
                let modifiers = modifiers(keys.as_ref().and_then(Option::as_deref))?;
                let (x, y) = self.point(*x, *y)?;
                self.click(x, y, *button, 1, modifiers).await
            }
            ComputerAction::DoubleClick { x, y, keys } => {
                let modifiers = modifiers(keys.as_ref().and_then(Option::as_deref))?;
                let (x, y) = self.point(*x, *y)?;
                self.click(x, y, ComputerMouseButton::Left, 1, modifiers).await?;
                self.click(x, y, ComputerMouseButton::Left, 2, modifiers).await
            }
            ComputerAction::Drag { path, keys } => {
                let modifiers = modifiers(keys.as_ref().and_then(Option::as_deref))?;
                self.drag(path, modifiers).await
            }
            ComputerAction::Keypress { keys } => self.keypress(keys).await,
            ComputerAction::Move { x, y, keys } => {
                let modifiers = modifiers(keys.as_ref().and_then(Option::as_deref))?;
                let (x, y) = self.point(*x, *y)?;
                self.mouse(MouseEvent {
                    kind: "mouseMoved",
                    x,
                    y,
                    modifiers,
                    ..MouseEvent::default()
                })
                .await
            }
            ComputerAction::Scroll {
                x,
                y,
                scroll_x,
                scroll_y,
                keys,
            } => {
                let modifiers = modifiers(keys.as_ref().and_then(Option::as_deref))?;
                let (x, y) = self.point(*x, *y)?;
                self.mouse(MouseEvent {
                    kind: "mouseWheel",
                    x,
                    y,
                    delta_x: Some(scroll_offset(*scroll_x)?),
                    delta_y: Some(scroll_offset(*scroll_y)?),
                    modifiers,
                    ..MouseEvent::default()
                })
                .await
            }
            ComputerAction::Type { text } => {
                self.connection.call(Some(&self.page), &InsertText { text }).await?;
                Ok(())
            }
            ComputerAction::Wait => {
                tokio::time::sleep(WAIT_ACTION).await;
                Ok(())
            }
            // Every call ends with a screenshot.
            ComputerAction::Screenshot => Ok(()),
        }
    }

    fn point(&self, x: i64, y: i64) -> Result<(f64, f64), ActionError> {
        let on_screen = |value: i64, limit: u32| u32::try_from(value).ok().filter(|value| *value < limit);
        match (on_screen(x, self.width), on_screen(y, self.height)) {
            (Some(x), Some(y)) => Ok((f64::from(x), f64::from(y))),
            _ => Err(ActionError::OutOfBounds {
                x,
                y,
                width: self.width,
                height: self.height,
            }),
        }
    }

    async fn mouse(&self, event: MouseEvent) -> Result<(), ActionError> {
        self.connection.call(Some(&self.page), &event).await?;
        Ok(())
    }

    async fn click(
        &self,
        x: f64,
        y: f64,
        button: ComputerMouseButton,
        click_count: u32,
        modifiers: u32,
    ) -> Result<(), ActionError> {
        let (name, mask) = button_name(button);
        self.mouse(MouseEvent {
            kind: "mouseMoved",
            x,
            y,
            modifiers,
            ..MouseEvent::default()
        })
        .await?;
        for (kind, buttons) in [("mousePressed", mask), ("mouseReleased", 0)] {
            self.mouse(MouseEvent {
                kind,
                x,
                y,
                button: Some(name),
                buttons: Some(buttons),
                click_count: Some(click_count),
                modifiers,
                ..MouseEvent::default()
            })
            .await?;
        }
        Ok(())
    }

    async fn drag(&self, path: &[ComputerPoint], modifiers: u32) -> Result<(), ActionError> {
        let points = path
            .iter()
            .map(|point| self.point(point.x, point.y))
            .collect::<Result<Vec<_>, _>>()?;
        let [(start_x, start_y), .., (end_x, end_y)] = points.as_slice() else {
            return Err(ActionError::ShortDrag);
        };
        self.mouse(MouseEvent {
            kind: "mouseMoved",
            x: *start_x,
            y: *start_y,
            modifiers,
            ..MouseEvent::default()
        })
        .await?;
        self.mouse(MouseEvent {
            kind: "mousePressed",
            x: *start_x,
            y: *start_y,
            button: Some("left"),
            buttons: Some(1),
            click_count: Some(1),
            modifiers,
            ..MouseEvent::default()
        })
        .await?;
        for (x, y) in &points[1..] {
            self.mouse(MouseEvent {
                kind: "mouseMoved",
                x: *x,
                y: *y,
                button: Some("left"),
                buttons: Some(1),
                modifiers,
                ..MouseEvent::default()
            })
            .await?;
        }
        self.mouse(MouseEvent {
            kind: "mouseReleased",
            x: *end_x,
            y: *end_y,
            button: Some("left"),
            buttons: Some(0),
            click_count: Some(1),
            modifiers,
            ..MouseEvent::default()
        })
        .await
    }

    /// Presses the keys as one chord: each goes down in order, then all come up in reverse.
    async fn keypress(&self, names: &[String]) -> Result<(), ActionError> {
        let keys = names
            .iter()
            .map(|name| keys::resolve(name).ok_or_else(|| ActionError::UnknownKey(name.clone())))
            .collect::<Result<Vec<DomKey>, _>>()?;
        let mut keys = keys;
        let mut held = 0;
        for key in &mut keys {
            held |= key.modifier;
            if held & keys::SHIFT != 0 {
                key.shift();
            }
            // Text is inserted only when no command modifier is held, so `ctrl+a` selects instead of typing.
            let text = key
                .text
                .as_deref()
                .filter(|_| held & (keys::CTRL | keys::ALT | keys::META) == 0);
            self.key(if text.is_some() { "keyDown" } else { "rawKeyDown" }, key, text, held)
                .await?;
        }
        for key in keys.iter().rev() {
            self.key("keyUp", key, None, held).await?;
            held &= !key.modifier;
        }
        Ok(())
    }

    async fn key(
        &self,
        kind: &'static str,
        key: &DomKey,
        text: Option<&str>,
        modifiers: u32,
    ) -> Result<(), ActionError> {
        self.connection
            .call(
                Some(&self.page),
                &KeyEvent {
                    kind,
                    key: &key.key,
                    code: &key.code,
                    windows_virtual_key_code: key.key_code,
                    text,
                    modifiers,
                },
            )
            .await?;
        Ok(())
    }
}

/// The modifier bits held by a pointer action's `keys`.
fn modifiers(keys: Option<&[String]>) -> Result<u32, ActionError> {
    keys::modifiers(keys).map_err(ActionError::NotModifier)
}

const fn button_name(button: ComputerMouseButton) -> (&'static str, u32) {
    match button {
        ComputerMouseButton::Left => ("left", 1),
        ComputerMouseButton::Right => ("right", 2),
        ComputerMouseButton::Wheel => ("middle", 4),
        ComputerMouseButton::Back => ("back", 8),
        ComputerMouseButton::Forward => ("forward", 16),
    }
}

/// A scroll offset as the protocol's number.
fn scroll_offset(value: i64) -> Result<f64, ActionError> {
    i32::try_from(value)
        .map(f64::from)
        .map_err(|_| ActionError::ScrollOutOfRange(value))
}

/// One audit record per executed action. Typed text is logged by length only.
pub(super) fn audit_action(action: &ComputerAction, error: Option<&ActionError>) {
    let kind = match action {
        ComputerAction::Click { .. } => "click",
        ComputerAction::DoubleClick { .. } => "double_click",
        ComputerAction::Drag { .. } => "drag",
        ComputerAction::Keypress { .. } => "keypress",
        ComputerAction::Move { .. } => "move",
        ComputerAction::Screenshot => "screenshot",
        ComputerAction::Scroll { .. } => "scroll",
        ComputerAction::Type { .. } => "type",
        ComputerAction::Wait => "wait",
    };
    let text_len = if let ComputerAction::Type { text } = action {
        Some(text.len())
    } else {
        None
    };
    match error {
        None => tracing::info!(target: "agentic.computer.audit", action = kind, text_len, outcome = "ok"),
        Some(error) => {
            tracing::info!(target: "agentic.computer.audit", action = kind, text_len, outcome = "failed", %error);
        }
    }
}
