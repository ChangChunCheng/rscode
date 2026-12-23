//! Opt-in native Windows check: a Microsoft Bopomofo composition started in one terminal pane does not reach the pane
//! a click moves to (gpui_platform_windows `fast::input_target`). It opens a real window and takes the mouse and the
//! keyboard for a few seconds. On an interactive desktop whose input methods include Microsoft Bopomofo:
//! `port/tools/checks/cargo-test -p app a_composition_stays_out_of_the_pane_a_click_moves_to --ignored`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{App, AppContext, Bounds, Pixels, Point, QuitMode, WindowBounds, WindowOptions, px, size};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::Input::Ime::{GCS_COMPSTR, IME_CMODE_NATIVE, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, ImmSetConversionStatus, ImmSetOpenStatus};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use super::super::Workbench;
use crate::terminal::ShellLaunchConfig;

type Received = Rc<RefCell<Vec<String>>>;

/// The longest a step waits for the window, the input method or a pane to answer.
const WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct Outcome {
    /// Both panes painted, so the clicks have somewhere to land.
    ready: bool,
    /// The first pane's composition before the click.
    composed: Option<String>,
    /// What the first pane got by the time the second was active.
    first_at_switch: Vec<String>,
    second_active: bool,
    /// The input method's composition state when the input was collected: `None` when it could not be read.
    composing_at_end: Option<bool>,
    second: Vec<String>,
}

fn send(inputs: &[INPUT]) {
    // SAFETY: `inputs` is a live slice of initialized INPUT structs, and the size is that of one.
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "SendInput was blocked: the desktop must be interactive and unlocked");
}

fn key(vk: u16) {
    let event = |flags| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } } };
    send(&[event(0), event(KEYEVENTF_KEYUP)]);
}

/// A left click at `at`, in the window's logical pixels.
fn click(hwnd: HWND, scale: f32, at: Point<Pixels>) {
    let mut point = POINT { x: (f32::from(at.x) * scale) as i32, y: (f32::from(at.y) * scale) as i32 };
    // SAFETY: a live window's HWND and a local POINT.
    unsafe { ClientToScreen(hwnd, &mut point) };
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

#[test]
#[ignore = "interactive Windows desktop with Microsoft Bopomofo; takes the mouse and the keyboard"]
fn a_composition_stays_out_of_the_pane_a_click_moves_to() {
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
    let outcome = Rc::new(RefCell::new(None::<Outcome>));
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
            let (first_received, second_received): (Received, Received) = Default::default();
            let (first, second) = window
                .update(cx, |workbench, window, cx| {
                    let launch = || ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
                    let first = workbench.add_terminal(launch(), None, window, cx);
                    let second = workbench.add_terminal(launch(), Some(first), window, cx);
                    for (id, received) in [(first, first_received.clone()), (second, second_received.clone())] {
                        workbench.terminal_view.instance_mut(id).unwrap().process_input = Some(Box::new(move |text| received.borrow_mut().push(text.to_owned())));
                    }
                    workbench.show_terminal_tab(window, cx);
                    (first, second)
                })
                .unwrap();
            let pause = async |cx: &mut gpui::AsyncApp, ms| cx.background_executor().timer(Duration::from_millis(ms)).await;
            // Each step waits, up to `WAIT`, for what it needs rather than a fixed delay.
            let deadline = || Instant::now() + WAIT;
            // The panes record their bounds when they paint.
            let (until, mut ready) = (deadline(), None);
            while ready.is_none() && Instant::now() < until {
                pause(cx, 50).await;
                ready = window
                    .update(cx, |workbench, window, _| {
                        let bounds = &workbench.terminal_view.pane_bounds;
                        let (first, second) = (*bounds.get(&first)?, *bounds.get(&second)?);
                        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).unwrap().as_raw() else { unreachable!("GPUI on Windows has Win32 handles") };
                        Some((handle.hwnd.get() as HWND, window.scale_factor(), first, second))
                    })
                    .unwrap();
            }
            let Some((hwnd, scale, first_bounds, second_bounds)) = ready else {
                *result.borrow_mut() = Some(Outcome::default());
                // Closed before the run ends, while the platform's thread-locals live: a window left open gets
                // messages as the test thread tears them down.
                let _ = window.update(cx, |_, window, _| window.remove_window());
                pause(cx, 300).await;
                cx.update(|cx| cx.quit());
                return;
            };
            click(hwnd, scale, first_bounds.center());
            pause(cx, 500).await;
            open_ime(hwnd);
            pause(cx, 300).await;
            // ㄨˇ, its first candidate (五) kept as the composition until Enter.
            key(u16::from(b'J'));
            key(u16::from(b'3'));
            let (until, mut composed) = (deadline(), None);
            while composed.is_none() && Instant::now() < until {
                pause(cx, 50).await;
                composed = window.update(cx, |workbench, _, _| workbench.terminal_view.instance(first).unwrap().preedit.clone()).unwrap();
            }
            click(hwnd, scale, second_bounds.center());
            let (until, mut second_active) = (deadline(), false);
            while !second_active && Instant::now() < until {
                pause(cx, 50).await;
                second_active = window.update(cx, |workbench, _, _| workbench.terminal_view.active_instance_id() == Some(second)).unwrap();
            }
            // A snapshot, not a record of the switch itself: a commit could still arrive later, which the checks on
            // the second pane's input below catch.
            let first_at_switch = first_received.borrow().clone();
            key(VK_RETURN);
            // Collected once the Enter has reached the second pane and the input method holds no composition, so a
            // result it delivers for the first pane's composition has arrived by then.
            let until = deadline();
            while (composing(hwnd) != Some(false) || !second_received.borrow().iter().any(|text| text == "\r")) && Instant::now() < until {
                pause(cx, 50).await;
            }
            let composing_at_end = composing(hwnd);
            *result.borrow_mut() = Some(Outcome { ready: true, composed, first_at_switch, second_active, composing_at_end, second: second_received.take() });
            // Closed before the run ends, while the platform's thread-locals live: a window left open gets
            // messages as the test thread tears them down.
            let _ = window.update(cx, |_, window, _| window.remove_window());
            pause(cx, 300).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    done.store(true, Ordering::SeqCst);
    let outcome = outcome.take().expect("the run ended before the check");
    eprintln!("{outcome:?}");
    assert!(outcome.ready, "the terminal panes did not paint within {WAIT:?}");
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
