//! Keeps text meant for one input recipient from reaching another that shares
//! its focus handle.
//!
//! Upstream tells input fields apart by `PlatformInputHandler::focus_id`. A
//! view can register several recipients under one focus handle, as the
//! terminal's panes do, and name each with `InputHandler::input_target`. Two
//! things then outlive the handler they started on:
//!
//! - an IME composition: Win32 keeps it open on the window's input context
//!   while GPUI replaces the handler at the next frame, so its result would be
//!   committed into the next recipient. It is cancelled before a handler for
//!   another recipient is installed, when either recipient names a target: a
//!   terminal pane's composition must not reach another pane or another field,
//!   nor another field's composition a terminal. Fields named by their focus
//!   alone keep upstream's handling. The cancel runs while the window holds no
//!   handler, so the messages it sends reach none.
//! - `WM_PASTE`, which `handle_paste_msg` defers: it pastes only if the handler
//!   at delivery is the same recipient, target included. A recipient that names
//!   a target gets an empty item for a clipboard without text and reads the
//!   clipboard's other formats itself at delivery, so that paste goes on only
//!   while the clipboard is still the one it was asked with.

use std::cell::Cell;

use gpui::{FocusId, PlatformInputHandler};
use windows::Win32::{
    System::{
        DataExchange::{GetClipboardSequenceNumber, IsClipboardFormatAvailable},
        Ole::CF_UNICODETEXT,
    },
    UI::Input::{
        Ime::{CPS_CANCEL, ImmNotifyIME, NI_COMPOSITIONSTR},
        KeyboardAndMouse::GetFocus,
    },
};

use crate::{WindowsWindowInner, events::ImeContext};

/// The focus and target of an input handler.
pub(crate) type Recipient = (Option<FocusId>, Option<u128>);

pub(crate) fn recipient(handler: &PlatformInputHandler) -> Recipient {
    (handler.focus_id(), handler.input_target())
}

/// The recipient of the handler last installed in the window.
#[derive(Default)]
pub(crate) struct InstalledInput(Cell<Option<Recipient>>);

/// Another recipient, where one of the two names a target. A change between
/// fields named by their focus alone is left to upstream.
fn target_changed<Focus: PartialEq>(previous: Option<(Focus, Option<u128>)>, next: (Focus, Option<u128>)) -> bool {
    previous.is_some_and(|previous| previous != next && (previous.1.is_some() || next.1.is_some()))
}

/// Forwarded to by `WindowsWindow::set_input_handler`, before it installs
/// `handler`.
pub(crate) fn before_install(window: &WindowsWindowInner, handler: &PlatformInputHandler) {
    let next = recipient(handler);
    let previous = window.state.fast_input_target.0.replace(Some(next));
    if target_changed(previous, next) && !window.state.fast_teardown.destroyed() {
        cancel_composition(window);
    }
}

fn cancel_composition(window: &WindowsWindowInner) {
    // The input context is per thread: only the window with the keyboard focus
    // owns the composition, as in `update_ime_enabled`.
    // SAFETY: `GetFocus` reads the calling thread's focus window and takes no pointers.
    if unsafe { GetFocus() } != window.hwnd {
        return;
    }
    let Some(context) = ImeContext::get(window.hwnd) else {
        return;
    };
    // SAFETY: `context` holds the window's input context until it is dropped
    // after this call. The call fails, harmlessly, when nothing is composing.
    let _ = unsafe { ImmNotifyIME(*context, NI_COMPOSITIONSTR, CPS_CANCEL, 0) };
}

/// The clipboard's sequence number, which every change to its contents moves.
pub(crate) fn clipboard_sequence() -> u32 {
    // SAFETY: `GetClipboardSequenceNumber` takes no arguments and only reads
    // the window station's counter; it needs no open clipboard.
    unsafe { GetClipboardSequenceNumber() }
}

/// Whether the clipboard holds text (Windows converts its other text formats
/// to this one), read or not.
pub(crate) fn clipboard_has_text() -> bool {
    // SAFETY: `IsClipboardFormatAvailable` takes a format id and needs no open
    // clipboard.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32) }.is_ok()
}

/// Whether a deferred paste may go on: one whose recipient reads the clipboard
/// itself (`asked` is the clipboard's sequence then) only while the clipboard
/// has not changed since `WM_PASTE`.
pub(crate) fn clipboard_unchanged(asked: Option<u32>, now: u32) -> bool {
    asked.is_none_or(|asked| asked == now)
}

#[cfg(test)]
mod tests {
    use super::{clipboard_unchanged, target_changed};

    #[test]
    fn a_paste_left_to_its_recipient_needs_the_clipboard_it_was_asked_with() {
        assert!(clipboard_unchanged(None, 7), "an item that holds the clipboard's text");
        assert!(clipboard_unchanged(Some(7), 7), "the same clipboard");
        assert!(!clipboard_unchanged(Some(7), 8), "another file list was copied before delivery");
    }

    #[test]
    fn a_change_to_or_from_a_target_cancels() {
        let (terminal, field, other_field) = (1, 2, 3);
        assert!(!target_changed(None, (terminal, Some(1))), "the first handler");
        assert!(!target_changed(Some((terminal, Some(1))), (terminal, Some(1))), "the same pane drawn again");
        assert!(target_changed(Some((terminal, Some(1))), (terminal, Some(2))), "another pane, or the same pane's next session");
        assert!(target_changed(Some((terminal, Some(1))), (field, None)), "from a pane to a field");
        assert!(target_changed(Some((field, None)), (terminal, Some(1))), "from a field to a pane");
        assert!(!target_changed(Some((field, None)), (field, None)), "a field drawn again");
        assert!(!target_changed(Some((field, None)), (other_field, None)), "fields named by their focus alone");
    }
}
