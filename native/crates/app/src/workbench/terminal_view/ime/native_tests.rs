//! Opt-in native Windows checks of terminal input (gpui_platform_windows `fast::input_target`). Each opens a real
//! window; the composition checks take the mouse and the keyboard for a few seconds and need Microsoft Bopomofo, the
//! paste check sends `WM_PASTE` and writes no clipboard. One at a time, as each centers a window of the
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

/// What the paste check saw, without the clipboard's contents: they are the machine's and stay out of test output.
#[derive(Debug, Default)]
struct NativePaste {
    focused: bool,
    /// The clipboard's text holds a line break, which the multi-line warning, refused in tests, would hold back.
    refused_line_break: bool,
    /// Whether the clipboard held text, which the paste must give, else the copied file's path.
    clipboard_had_text: bool,
    pastes: usize,
    /// The one paste was the clipboard's text, or the file's path when there was none.
    matched: bool,
}

/// `WM_PASTE` to a terminal pane takes the Paste command's paste: the clipboard's text, else the first file copied in
/// the Explorer (`code/file-list`). The check writes no clipboard: the machine's is read as it is, and the file list is
/// the test pasteboard of `clipboard.rs`. It reports no clipboard contents, only whether the paste matched them.
#[test]
#[ignore = "Windows desktop session; sends WM_PASTE"]
fn a_platform_paste_takes_the_terminal_paste_command_s_paste() {
    let dir = std::env::temp_dir().join(format!("rscode-native-paste-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    let path = crate::editor_history::file_path(&crate::editor_history::file_uri_string(&file)).unwrap().to_string_lossy().into_owned();
    let outcome = run_native(1, async move |cx, run| {
        // Focused by the workbench, not a click: the check sends the window a message and no desktop input.
        let _ = run.window.update(cx, |workbench, window, cx| window.focus(&workbench.terminal_view.focus, cx));
        if !wait_until(cx, run, |workbench, window| workbench.terminal_view.focus.is_focused(window)).await {
            return NativePaste::default();
        }
        pause(cx, 300).await;
        let clipboard_text: String = cx.update(|cx| {
            crate::clipboard::write_resources(&[file.clone()], cx);
            cx.read_from_clipboard()
                .map(|item| item.entries().iter().filter_map(|entry| if let gpui::ClipboardEntry::String(string) = entry { Some(string.text.clone()) } else { None }).collect())
                .unwrap_or_default()
        });
        let clipboard_had_text = !clipboard_text.is_empty();
        if clipboard_text.contains(['\n', '\r']) {
            return NativePaste { focused: true, refused_line_break: true, clipboard_had_text, ..NativePaste::default() };
        }
        let expected = if clipboard_had_text { clipboard_text } else { path };
        let received = run.received[0].clone();
        paste_message(run.hwnd);
        wait_until(cx, run, |_, _| !received.borrow().is_empty()).await;
        let pasted = received.take();
        NativePaste { focused: true, refused_line_break: false, clipboard_had_text, pastes: pasted.len(), matched: pasted == [expected] }
    });
    std::fs::remove_dir_all(&dir).unwrap();
    eprintln!("{outcome:?}");
    let outcome = outcome.expect("the terminal pane did not paint in time");
    assert!(outcome.focused, "the terminal did not take the focus");
    assert!(!outcome.refused_line_break, "the clipboard's text holds a line break; copy one line, or nothing");
    assert_eq!(outcome.pastes, 1, "WM_PASTE did not paste once: {outcome:?}");
    let source = if outcome.clipboard_had_text { "the clipboard's text" } else { "the copied file's path" };
    assert!(outcome.matched, "WM_PASTE did not paste {source}, as the Paste command does");
}
