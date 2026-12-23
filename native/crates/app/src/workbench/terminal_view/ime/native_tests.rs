//! Opt-in native Windows checks of terminal input (gpui_platform_windows `fast::input_target`). Each opens a real
//! window; the composition checks take the mouse and the keyboard for a few seconds and need Microsoft Bopomofo, the
//! paste check sends `WM_PASTE` and puts the clipboard back afterwards. One at a time, as each centers a window of the
//! same size, on an interactive, unlocked desktop:
//! `port/tools/checks/cargo-test -p app ime::native_tests --ignored --test-threads=1`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{App, AppContext, AsyncApp, Bounds, Pixels, Point, QuitMode, WindowBounds, WindowHandle, WindowOptions, px, size};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats, GetClipboardFormatNameW, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW,
};
use windows_sys::Win32::UI::Input::Ime::{GCS_COMPSTR, IME_CMODE_NATIVE, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetConversionStatus, ImmSetOpenStatus};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VK_RETURN, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetForegroundWindow, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SendMessageW, WM_PASTE, WindowFromPoint};

use super::super::Workbench;
use crate::terminal::ShellLaunchConfig;
use crate::workbench::input_box_view::InputId;

type Received = Rc<RefCell<Vec<String>>>;

/// The longest a step waits for the window, the input method or a pane to answer.
const WAIT: Duration = Duration::from_secs(5);

/// The clipboard format Explorer copies files in (`clipboard.rs`).
const FILE_FORMAT: &str = "code/file-list";

/// Input for the whole desktop: the callers check first that it reaches the test's window, so a window that took the
/// foreground or covers the click's point does not get it.
fn send(inputs: &[INPUT]) {
    // SAFETY: `inputs` is a live slice of initialized INPUT structs, and the size is that of one.
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "SendInput was blocked: the desktop must be interactive and unlocked");
}

/// A key press for the foreground window, only while that is the test's window.
fn key(hwnd: HWND, vk: u16) {
    // SAFETY: GetForegroundWindow takes no arguments.
    assert_eq!(unsafe { GetForegroundWindow() }, hwnd, "another window is in the foreground: the test sends it no key");
    let event = |flags| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } } };
    send(&[event(0), event(KEYEVENTF_KEYUP)]);
}

/// ㄨˇ in Microsoft Bopomofo: its first candidate (五) kept as the composition until Enter.
fn type_wu(hwnd: HWND) {
    key(hwnd, u16::from(b'J'));
    key(hwnd, u16::from(b'3'));
}

/// ㄅㄚ and the first tone in Microsoft Bopomofo: a composition other than `type_wu`'s (八).
fn type_ba(hwnd: HWND) {
    key(hwnd, u16::from(b'1'));
    key(hwnd, u16::from(b'8'));
    key(hwnd, VK_SPACE);
}

/// A left click at `at`, in the window's logical pixels, only while the test's window is the one at that point.
fn click(hwnd: HWND, scale: f32, at: Point<Pixels>) {
    let mut point = POINT { x: (f32::from(at.x) * scale) as i32, y: (f32::from(at.y) * scale) as i32 };
    // SAFETY: a live window's HWND and a local POINT.
    unsafe { ClientToScreen(hwnd, &mut point) };
    // SAFETY: WindowFromPoint takes the point by value; GetAncestor a window handle, null included.
    let under = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
    assert_eq!(under, hwnd, "another window covers the click's point: the test does not click it");
    // SAFETY: GetSystemMetrics takes no pointers.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN) - 1, GetSystemMetrics(SM_CYSCREEN) - 1) };
    let event = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: point.x * 65535 / width, dy: point.y * 65535 / height, mouseData: 0, dwFlags: flags | MOUSEEVENTF_ABSOLUTE, time: 0, dwExtraInfo: 0 } },
    };
    send(&[event(MOUSEEVENTF_MOVE), event(MOUSEEVENTF_LEFTDOWN), event(MOUSEEVENTF_LEFTUP)]);
}

/// Microsoft Bopomofo, opened in its Chinese mode on the window's input context.
fn open_ime(hwnd: HWND) {
    // SAFETY: a live window's HWND; the context is released once, after the two calls on it.
    unsafe {
        let context = ImmGetContext(hwnd);
        assert!(!context.is_null(), "the window has no input context: is Microsoft Bopomofo the input method?");
        ImmSetOpenStatus(context, 1);
        ImmSetConversionStatus(context, IME_CMODE_NATIVE, 0);
        ImmReleaseContext(hwnd, context);
    }
}

/// Whether the window's input context holds a composition string, the input method not finished with it; `None` when
/// the context or the string cannot be read (`ImmGetCompositionStringW` returns a negative `IMM_ERROR_*`).
fn composing(hwnd: HWND) -> Option<bool> {
    // SAFETY: a live window's HWND; a null buffer of length 0 asks only for the length; the context is released once.
    unsafe {
        let context = ImmGetContext(hwnd);
        if context.is_null() {
            return None;
        }
        let length = ImmGetCompositionStringW(context, GCS_COMPSTR, std::ptr::null_mut(), 0);
        ImmReleaseContext(hwnd, context);
        (length >= 0).then_some(length > 0)
    }
}

/// `WM_PASTE` to the window, as an accessibility tool or another program sends it. Synchronous: the window procedure
/// has queued its deferred paste when this returns.
fn paste_message(hwnd: HWND) {
    // SAFETY: a live window's HWND; WM_PASTE takes no parameters.
    unsafe { SendMessageW(hwnd, WM_PASTE, 0, 0) };
}

/// The window the scenario runs in: its terminals, in the order made, each splitting the one before, with what each
/// sent to its process.
struct Run {
    window: WindowHandle<Workbench>,
    hwnd: HWND,
    scale: f32,
    terminals: Vec<u32>,
    received: Vec<Received>,
    panes: Vec<Bounds<Pixels>>,
}

async fn pause(cx: &mut AsyncApp, ms: u64) {
    cx.background_executor().timer(Duration::from_millis(ms)).await;
}

/// Polls `check` on the workbench every 50 ms until it is true or `WAIT` passes; the last answer, `false` once the
/// window is closed.
async fn wait_until(cx: &mut AsyncApp, run: &Run, mut check: impl FnMut(&Workbench, &gpui::Window) -> bool) -> bool {
    let until = Instant::now() + WAIT;
    loop {
        let Ok(met) = run.window.update(cx, |workbench, window, _| check(workbench, window)) else { return false };
        if met || Instant::now() >= until {
            return met;
        }
        pause(cx, 50).await;
    }
}

/// Opens a workbench with `terminals` terminal panes, waits until they paint, then runs `scenario` in it. `None` when the
/// panes did not paint within `WAIT`. A watchdog ends the process if the run hangs.
fn run_native<O: 'static>(terminals: usize, scenario: impl AsyncFnOnce(&mut AsyncApp, &Run) -> O + 'static) -> Option<O> {
    let done = Arc::new(AtomicBool::new(false));
    let watchdog = done.clone();
    std::thread::spawn(move || {
        let start = Instant::now();
        while !watchdog.load(Ordering::SeqCst) {
            if start.elapsed() > Duration::from_secs(60) {
                eprintln!("watchdog: no result in 60 s");
                std::process::exit(90);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let outcome = Rc::new(RefCell::new(None::<Option<O>>));
    let result = outcome.clone();
    gpui_platform::application().run(move |cx: &mut App| {
        cx.set_quit_mode(QuitMode::Explicit);
        let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
        let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
        let theme = crate::theme::load_theme(&[themes], "Dark Modern").unwrap();
        let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1024.), px(768.)), cx))), ..WindowOptions::default() };
        let opened = cx.open_window(options, |_, cx| {
            cx.new(|cx| Workbench::new(theme, app_root, None, crate::languages::Languages::new(&[]), crate::default_settings(), crate::host_sync::HostSync::new(std::sync::mpsc::channel().0), cx))
        });
        cx.spawn(async move |cx| {
            let window = opened.await.unwrap();
            let received: Vec<Received> = (0..terminals).map(|_| Received::default()).collect();
            let ids = window
                .update(cx, |workbench, window, cx| {
                    let launch = || ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
                    let mut ids: Vec<u32> = Vec::new();
                    for sink in &received {
                        let id = workbench.add_terminal(launch(), ids.last().copied(), window, cx);
                        let sink = sink.clone();
                        workbench.terminal_view.instance_mut(id).unwrap().process_input = Some(Box::new(move |text| sink.borrow_mut().push(text.to_owned())));
                        ids.push(id);
                    }
                    workbench.show_terminal_tab(window, cx);
                    ids
                })
                .unwrap();
            // The panes record their bounds when they paint.
            let (until, mut ready) = (Instant::now() + WAIT, None);
            while ready.is_none() && Instant::now() < until {
                pause(cx, 50).await;
                ready = window
                    .update(cx, |workbench, window, _| {
                        let panes = ids.iter().map(|id| workbench.terminal_view.pane_bounds.get(id).copied()).collect::<Option<Vec<_>>>()?;
                        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).unwrap().as_raw() else { unreachable!("GPUI on Windows has Win32 handles") };
                        Some((handle.hwnd.get() as HWND, window.scale_factor(), panes))
                    })
                    .unwrap();
            }
            let outcome = match ready {
                Some((hwnd, scale, panes)) => Some(scenario(cx, &Run { window, hwnd, scale, terminals: ids, received, panes }).await),
                None => None,
            };
            *result.borrow_mut() = Some(outcome);
            // Closed before the run ends, while the platform's thread-locals live: a window left open gets messages as
            // the test thread tears them down.
            let _ = window.update(cx, |_, window, _| window.remove_window());
            pause(cx, 300).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    done.store(true, Ordering::SeqCst);
    outcome.take().expect("the run ended before the check")
}

#[derive(Debug, Default)]
struct PaneSwitch {
    /// The first pane's composition before the click.
    composed: Option<String>,
    /// What the first pane got by the time the second was active.
    first_at_switch: Vec<String>,
    second_active: bool,
    /// The input method's composition state when the input was collected: `None` when it could not be read.
    composing_at_end: Option<bool>,
    second: Vec<String>,
}

/// A composition started in one terminal pane does not reach the pane a click moves to.
#[test]
#[ignore = "interactive Windows desktop with Microsoft Bopomofo; takes the mouse and the keyboard"]
fn a_composition_stays_out_of_the_pane_a_click_moves_to() {
    let outcome = run_native(2, async |cx, run| {
        let (first, second) = (run.terminals[0], run.terminals[1]);
        click(run.hwnd, run.scale, run.panes[0].center());
        pause(cx, 500).await;
        open_ime(run.hwnd);
        pause(cx, 300).await;
        type_wu(run.hwnd);
        let mut composed = None;
        wait_until(cx, run, |workbench, _| {
            composed = workbench.terminal_view.instance(first).unwrap().preedit.clone();
            composed.is_some()
        })
        .await;
        click(run.hwnd, run.scale, run.panes[1].center());
        let second_active = wait_until(cx, run, |workbench, _| workbench.terminal_view.active_instance_id() == Some(second)).await;
        if composed.is_none() || !second_active {
            return PaneSwitch { composed, second_active, ..PaneSwitch::default() };
        }
        // A snapshot, not a record of the switch itself: a commit could still arrive later, which the checks on the
        // second pane's input below catch.
        let first_at_switch = run.received[0].borrow().clone();
        key(run.hwnd, VK_RETURN);
        // Collected once the Enter has reached the second pane and the input method holds no composition, so a result
        // it delivers for the first pane's composition has arrived by then.
        let second_received = run.received[1].clone();
        wait_until(cx, run, |_, _| composing(run.hwnd) == Some(false) && second_received.borrow().iter().any(|text| text == "\r")).await;
        PaneSwitch { composed, first_at_switch, second_active, composing_at_end: composing(run.hwnd), second: second_received.take() }
    });
    eprintln!("{outcome:?}");
    let outcome = outcome.expect("the terminal panes did not paint in time");
    let composed = outcome.composed.clone().expect("Microsoft Bopomofo composed nothing in the first pane: is it the active input method?");
    assert!(outcome.second_active, "the click did not make the second pane active: {outcome:?}");
    // Committing on the click, into the first pane, is right too, but leaves no composition for the switch to cancel.
    assert!(
        !outcome.first_at_switch.iter().any(|text| text.contains(composed.as_str())),
        "the input method committed before the switch; cancellation was not exercised: {outcome:?}"
    );
    assert_eq!(outcome.composing_at_end, Some(false), "the input method's composition did not end, or could not be read: {outcome:?}");
    assert!(!outcome.second.iter().any(|text| text.contains(composed.as_str())), "the composition of the first pane reached the second: {outcome:?}");
    assert!(outcome.second.iter().all(|text| text.is_ascii()), "the second pane got composed text: {outcome:?}");
    assert!(outcome.second.iter().any(|text| text == "\r"), "the Enter after the switch did not reach the second pane: {outcome:?}");
}

#[derive(Debug, Default)]
struct FieldToTerminal {
    /// The terminal find field's value while it composed.
    field_composed: Option<String>,
    terminal_focused: bool,
    /// An input element still marked as composing once the terminal had the focus.
    field_mark_after_switch: bool,
    /// The terminal's own composition after the switch.
    terminal_composed: Option<String>,
    composing_at_end: Option<bool>,
    received: Vec<String>,
}

/// A composition left in a text field as a click moves the focus to a terminal does not reach the terminal, and does
/// not keep the terminal from composing (the field's stale mark held the keys and refused the terminal's preedit).
#[test]
#[ignore = "interactive Windows desktop with Microsoft Bopomofo; takes the mouse and the keyboard"]
fn a_terminal_composes_after_a_click_from_a_composing_field() {
    let outcome = run_native(1, async |cx, run| {
        let id = run.terminals[0];
        click(run.hwnd, run.scale, run.panes[0].center());
        pause(cx, 500).await;
        let _ = run.window.update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.terminal.focusFind", Vec::new(), window, cx)));
        wait_until(cx, run, |workbench, window| workbench.focused_input(window) == Some(InputId::TerminalFind)).await;
        open_ime(run.hwnd);
        pause(cx, 300).await;
        type_ba(run.hwnd);
        let mut field_composed = None;
        wait_until(cx, run, |workbench, _| {
            field_composed = workbench.input_view(InputId::TerminalFind).marked.is_some().then(|| workbench.terminal_view.find.input.value.clone());
            field_composed.is_some()
        })
        .await;
        click(run.hwnd, run.scale, run.panes[0].center());
        let terminal_focused = wait_until(cx, run, |workbench, window| workbench.terminal_view.focus.is_focused(window)).await;
        let field_mark_after_switch = !wait_until(cx, run, |workbench, _| !workbench.input_composing()).await;
        if field_composed.is_none() || !terminal_focused {
            return FieldToTerminal { field_composed, terminal_focused, field_mark_after_switch, ..FieldToTerminal::default() };
        }
        open_ime(run.hwnd);
        pause(cx, 300).await;
        type_wu(run.hwnd);
        let mut terminal_composed = None;
        wait_until(cx, run, |workbench, _| {
            terminal_composed = workbench.terminal_view.instance(id).unwrap().preedit.clone();
            terminal_composed.is_some()
        })
        .await;
        if terminal_composed.is_none() {
            return FieldToTerminal { field_composed, terminal_focused, field_mark_after_switch, ..FieldToTerminal::default() };
        }
        key(run.hwnd, VK_RETURN);
        let received = run.received[0].clone();
        wait_until(cx, run, |_, _| composing(run.hwnd) == Some(false) && !received.borrow().is_empty()).await;
        FieldToTerminal { field_composed, terminal_focused, field_mark_after_switch, terminal_composed, composing_at_end: composing(run.hwnd), received: received.take() }
    });
    eprintln!("{outcome:?}");
    let outcome = outcome.expect("the terminal pane did not paint in time");
    let field = outcome.field_composed.clone().expect("Microsoft Bopomofo composed nothing in the find field: is it the active input method?");
    assert!(outcome.terminal_focused, "the click did not focus the terminal: {outcome:?}");
    assert!(!outcome.field_mark_after_switch, "the find field still holds a composition mark: {outcome:?}");
    let composed = outcome.terminal_composed.clone().expect("the terminal did not compose after the switch");
    assert!(!composed.contains(field.as_str()) && !field.contains(composed.as_str()), "the field and the terminal composed the same text, so a leak cannot be told apart: {outcome:?}");
    assert!(!outcome.received.iter().any(|text| text.contains(field.as_str())), "the field's composition reached the terminal: {outcome:?}");
    assert_eq!(outcome.composing_at_end, Some(false), "the input method's composition did not end, or could not be read: {outcome:?}");
    assert_eq!(outcome.received.concat(), composed, "Enter did not commit the terminal's composition exactly once: {outcome:?}");
}

/// The clipboard formats a snapshot of GPUI's `ClipboardItem` puts back whole: text, the formats Windows makes from it,
/// and GPUI's own metadata beside it.
const RESTORABLE: [u32; 4] = [1 /* CF_TEXT */, 7 /* CF_OEMTEXT */, 13 /* CF_UNICODETEXT */, 16 /* CF_LOCALE */];
const RESTORABLE_NAMES: [&str; 2] = ["GPUI internal text hash", "GPUI internal metadata"];

/// The clipboard as the check found it: whether it held anything, and the formats a `ClipboardItem` cannot put back,
/// by name or id; `None` when it could not be opened.
struct Preflight {
    held_any: bool,
    unrestorable: Vec<String>,
}

/// Opens the clipboard, trying for a second while another program has it open.
fn open_clipboard(hwnd: HWND) -> bool {
    for _ in 0..20 {
        // SAFETY: a live window's HWND; the callers close the clipboard once when this returns true.
        if unsafe { OpenClipboard(hwnd) } != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn preflight(hwnd: HWND) -> Option<Preflight> {
    if !open_clipboard(hwnd) {
        return None;
    }
    let (mut held_any, mut unrestorable) = (false, Vec::new());
    // SAFETY: the clipboard is open (above) and closed once below; EnumClipboardFormats and GetClipboardFormatNameW
    // run while it is open, the name into a local buffer of the length given.
    unsafe {
        let mut format = 0;
        loop {
            format = EnumClipboardFormats(format);
            if format == 0 {
                break;
            }
            held_any = true;
            let mut name = [0u16; 128];
            let length = GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32);
            let name = String::from_utf16_lossy(&name[..length.max(0) as usize]);
            if !RESTORABLE.contains(&format) && !RESTORABLE_NAMES.contains(&name.as_str()) {
                unrestorable.push(if name.is_empty() { format.to_string() } else { name });
            }
        }
        CloseClipboard();
    }
    Some(Preflight { held_any, unrestorable })
}

/// Empties the clipboard, as it was before the check when it held nothing; whether it is empty now.
fn empty_clipboard(hwnd: HWND) -> bool {
    if !open_clipboard(hwnd) {
        return false;
    }
    // SAFETY: the clipboard is open (above), emptied while open and closed once; CountClipboardFormats reads it.
    unsafe {
        EmptyClipboard();
        let empty = CountClipboardFormats() == 0;
        CloseClipboard();
        empty
    }
}

/// Whether the clipboard holds `format` (a registered name) and, when `text`, text: another program reading the clipboard
/// right after a write (clipboard history) can make that write fail without a word.
fn clipboard_has(format: &str, text: bool) -> bool {
    let name: Vec<u16> = format.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name that outlives the call; IsClipboardFormatAvailable needs no open clipboard.
    unsafe { IsClipboardFormatAvailable(RegisterClipboardFormatW(name.as_ptr())) != 0 && (!text || IsClipboardFormatAvailable(13 /* CF_UNICODETEXT */) != 0) }
}

/// Waits until the clipboard has opened cleanly for 200 ms, at most two seconds: a program that reads every change
/// (clipboard history) holds it open, on and off, for up to about 300 ms after a write, and a paste then cannot read
/// it, as a user's paste right after a copy could not.
async fn settle_clipboard(cx: &mut AsyncApp, hwnd: HWND) {
    let (until, mut clean) = (Instant::now() + Duration::from_secs(2), 0);
    while clean < 10 && Instant::now() < until {
        // SAFETY: a live window's HWND.
        clean = if unsafe { OpenClipboard(hwnd) } != 0 {
            // SAFETY: closes, once, the clipboard just opened.
            unsafe { CloseClipboard() };
            clean + 1
        } else {
            0
        };
        pause(cx, 20).await;
    }
}

fn clipboard_sequence() -> u32 {
    // SAFETY: GetClipboardSequenceNumber takes no arguments.
    unsafe { GetClipboardSequenceNumber() }
}

/// Puts the saved clipboard back, unless something else copied since the check's last write (`ours`), and reads it
/// back: whether the clipboard holds what was saved.
async fn restore_clipboard(cx: &mut AsyncApp, hwnd: HWND, saved: Option<gpui::ClipboardItem>, ours: u32) -> Result<(), &'static str> {
    if clipboard_sequence() != ours {
        return Err("something else copied during the check, so the clipboard was left as it was");
    }
    for _ in 0..10 {
        let restored = match &saved {
            Some(saved) => {
                cx.update(|cx| cx.write_to_clipboard(saved.clone()));
                cx.update(|cx| cx.read_from_clipboard()).as_ref() == Some(saved)
            }
            None => empty_clipboard(hwnd),
        };
        if restored {
            return Ok(());
        }
        pause(cx, 100).await;
    }
    Err("the clipboard could not be put back: it still holds the check's file list")
}

#[derive(Debug, Default)]
struct NativePaste {
    focused: bool,
    /// Why the check wrote nothing: the clipboard could not be put back, or not read the same twice.
    refused: Option<String>,
    /// The terminal's input after a `WM_PASTE` of a copied file.
    pasted: Vec<String>,
    /// After a `WM_PASTE` of a copied file beside empty text.
    pasted_beside_empty_text: Vec<String>,
    /// After a `WM_PASTE` whose clipboard another copy replaced before the deferred paste ran.
    after_change: Vec<String>,
    /// The clipboard put back and read back as saved, or why not.
    restored: Option<Result<(), &'static str>>,
}

/// `WM_PASTE` of a clipboard holding a copied file and no text, or empty text, pastes the file's path, as the Paste
/// command does, and pastes nothing when the clipboard changes before the deferred paste runs. The platform reads the
/// machine's clipboard; the workbench's file list is the test pasteboard of `clipboard.rs`, so both are written. The
/// check writes only to a clipboard it can put back whole (empty, or text) and read the same twice, puts it back
/// whatever the steps did (the window closed included) unless something else copied meanwhile, and reads it back; a
/// process killed midway leaves its file list there.
#[test]
#[ignore = "Windows desktop session; writes the clipboard and puts it back"]
fn a_platform_paste_of_a_copied_file_pastes_its_path() {
    let dir = std::env::temp_dir().join(format!("rscode-native-paste-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
    let path_of = |file: &Path| crate::editor_history::file_path(&crate::editor_history::file_uri_string(file)).unwrap().to_string_lossy().into_owned();
    let (path_a, path_b) = (path_of(&a), path_of(&b));
    let outcome = run_native(1, async move |cx, run| {
        // The clipboard's sequence number after the write, `None` when the write did not take in ten tries.
        let copy = |file: &Path, beside_empty_text: bool, cx: &mut AsyncApp| {
            for _ in 0..10 {
                cx.update(|cx| {
                    if beside_empty_text {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
                    }
                    cx.write_clipboard_format(FILE_FORMAT, crate::editor_history::file_uri_string(file).into_bytes(), beside_empty_text);
                    crate::clipboard::write_resources(&[file.to_path_buf()], cx);
                });
                if clipboard_has(FILE_FORMAT, beside_empty_text) {
                    return Some(clipboard_sequence());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            None
        };
        // Focused by the workbench, not a click: the check sends the window a message and no desktop input.
        let _ = run.window.update(cx, |workbench, window, cx| window.focus(&workbench.terminal_view.focus, cx));
        if !wait_until(cx, run, |workbench, window| workbench.terminal_view.focus.is_focused(window)).await {
            return NativePaste::default();
        }
        pause(cx, 300).await;
        let refuse = |why: String| NativePaste { focused: true, refused: Some(why), ..NativePaste::default() };
        let before = clipboard_sequence();
        let Some(found) = preflight(run.hwnd) else { return refuse("the clipboard could not be opened".into()) };
        if !found.unrestorable.is_empty() {
            return refuse(format!("the clipboard holds formats the check could not put back; copy some text first: {:?}", found.unrestorable));
        }
        let saved = cx.update(|cx| cx.read_from_clipboard());
        if clipboard_sequence() != before {
            return refuse("the clipboard changed while the check read it".into());
        }
        if found.held_any && saved.is_none() {
            return refuse("the clipboard holds text the check could not read".into());
        }
        let received = run.received[0].clone();
        let mut outcome = NativePaste { focused: true, ..NativePaste::default() };
        // The last write of the check, for the restore; a step whose write did not take ends the steps.
        let mut ours = clipboard_sequence();
        'steps: {
            let Some(sequence) = copy(&a, false, cx) else { break 'steps };
            ours = sequence;
            settle_clipboard(cx, run.hwnd).await;
            paste_message(run.hwnd);
            wait_until(cx, run, |_, _| !received.borrow().is_empty()).await;
            outcome.pasted = received.take();
            let Some(sequence) = copy(&a, true, cx) else { break 'steps };
            ours = sequence;
            settle_clipboard(cx, run.hwnd).await;
            paste_message(run.hwnd);
            wait_until(cx, run, |_, _| !received.borrow().is_empty()).await;
            outcome.pasted_beside_empty_text = received.take();
            let Some(sequence) = copy(&a, false, cx) else { break 'steps };
            ours = sequence;
            settle_clipboard(cx, run.hwnd).await;
            paste_message(run.hwnd);
            // Before the deferred paste runs: nothing has yielded to the executor since the message.
            let Some(sequence) = copy(&b, false, cx) else { break 'steps };
            ours = sequence;
            pause(cx, 1000).await;
            outcome.after_change = received.take();
        }
        outcome.restored = Some(restore_clipboard(cx, run.hwnd, saved, ours).await);
        outcome
    });
    std::fs::remove_dir_all(&dir).unwrap();
    eprintln!("{outcome:?}");
    let outcome = outcome.expect("the terminal pane did not paint in time");
    assert!(outcome.focused, "the terminal did not take the focus");
    assert_eq!(outcome.refused, None, "the check did not run");
    assert_eq!(outcome.restored, Some(Ok(())), "the clipboard was not put back");
    assert_eq!(outcome.pasted, [path_a.clone()], "WM_PASTE did not paste the copied file's path");
    assert_eq!(outcome.pasted_beside_empty_text, [path_a], "WM_PASTE did not paste the copied file's path beside empty text");
    assert!(!outcome.after_change.iter().any(|text| text.contains(&path_b)), "the deferred paste read a clipboard copied after WM_PASTE: {outcome:?}");
    assert!(outcome.after_change.is_empty(), "a paste went through after the clipboard changed: {outcome:?}");
}
