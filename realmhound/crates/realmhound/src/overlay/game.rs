//! Tracks the game client window that owns RealmHound's verified main
//! connection.
//!
//! Overlays are in-game furniture: they belong on screen exactly while the
//! game window that produced the tracked socket is visible and unminimized,
//! and either the linked game or RealmHound is foreground. Unknown attachment or
//! inspection failures hide them.

use std::time::{Duration, Instant};

use realmhound_core::stream::ConnectionKey;

use super::platform::{self, Process, WindowFocus};

/// How often to retry a failed process/window lookup, in either direction.
const LOOKUP_INTERVAL: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GamePoll {
    pub attached: bool,
    /// True on the poll where focus transitioned into the linked game window.
    pub entered_game: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitReason {
    NoSocketOwner,
    NoWindow(u32),
}

/// The game client associated with the current session.
///
/// The association is deliberately sticky: the main connection changes on
/// every area change, but the client process does not. A process handle is
/// retained until the process exits, and only then is the next connection
/// resolved into a new association.
pub(super) struct GameWindow {
    pid: Option<u32>,
    process: Option<Process>,
    process_name: Option<String>,
    window: Option<isize>,
    next_process: Option<Instant>,
    next_window: Option<Instant>,
    next_poll: Option<Instant>,
    last_error: Option<String>,
    wait_reason: Option<WaitReason>,
    focus: WindowFocus,
}

impl Default for GameWindow {
    fn default() -> Self {
        Self {
            pid: None,
            process: None,
            process_name: None,
            window: None,
            next_process: None,
            next_window: None,
            next_poll: None,
            last_error: None,
            wait_reason: None,
            focus: WindowFocus::Inactive,
        }
    }
}

impl GameWindow {
    /// Poll the attached client and return whether its game window is on screen
    /// and either the linked game or RealmHound is foreground right now.
    pub fn poll(&mut self, connection: Option<ConnectionKey>) -> GamePoll {
        let now = Instant::now();
        if self.next_poll.is_some_and(|at| at > now) {
            return GamePoll {
                attached: self.focus.is_active(),
                entered_game: false,
            };
        }
        self.next_poll = Some(now + POLL_INTERVAL);
        let prev_focus = self.focus;
        self.focus = WindowFocus::Inactive;
        if let Some(process) = self.process.as_ref() {
            match process.is_alive() {
                Ok(true) => {}
                Ok(false) => self.detach(),
                Err(error) => {
                    // Unreadable evidence is not an exit: retain the verified
                    // association, but never show an uninspected window.
                    self.fail(error);
                    return GamePoll::default();
                }
            }
        }

        if self.process.is_none() {
            self.resolve_process(connection);
        }
        if let Some(pid) = self.pid {
            if self.window.is_none() {
                self.find_window(pid);
            }
        }

        let (Some(window), Some(pid)) = (self.window, self.pid) else {
            return GamePoll::default();
        };
        // Catch minimize/focus/exit transitions even without a connection event.
        match platform::game_window_active(window, pid) {
            Ok(Some(focus)) => {
                self.focus = focus;
                self.last_error = None;
                self.wait_reason = None;
                if focus != prev_focus {
                    tracing::debug!(
                        "[OVERLAY] focus {:?} -> {:?} (pid={pid})",
                        prev_focus,
                        focus
                    );
                }
            }
            Ok(None) => {
                tracing::info!("[OVERLAY] tracked game window disappeared for pid={pid}");
                self.window = None;
                self.next_window = None;
                self.focus = WindowFocus::Inactive;
            }
            Err(error) => self.fail(error),
        }
        GamePoll {
            attached: self.focus.is_active(),
            entered_game: prev_focus != WindowFocus::Game && self.focus == WindowFocus::Game,
        }
    }

    fn resolve_process(&mut self, connection: Option<ConnectionKey>) {
        let Some(connection) = connection else {
            return;
        };
        if !due(&mut self.next_process) {
            return;
        }
        match crate::client_process::connection_process_id(&connection) {
            Ok(Some(pid)) => match Process::open(pid) {
                Ok(process) => {
                    let name = process.image_name();
                    tracing::info!(
                        "[OVERLAY] linked to process pid={pid} ({})",
                        name.as_deref().unwrap_or("unknown")
                    );
                    self.pid = Some(pid);
                    self.process = Some(process);
                    self.process_name = name;
                    self.window = None;
                    self.next_process = None;
                    self.next_window = None;
                    self.last_error = None;
                    self.wait_reason = None;
                }
                Err(error) => self.fail(error),
            },
            Ok(None) => self.log_wait(WaitReason::NoSocketOwner),
            Err(error) => self.fail(error),
        }
    }

    fn find_window(&mut self, pid: u32) {
        if !due(&mut self.next_window) {
            return;
        }
        match platform::game_window(pid) {
            Ok(Some(window)) => {
                tracing::info!("[OVERLAY] tracking game window for pid={pid}");
                self.window = Some(window);
                self.next_window = None;
                self.last_error = None;
                self.wait_reason = None;
            }
            Ok(None) => self.log_wait(WaitReason::NoWindow(pid)),
            Err(error) => self.fail(error),
        }
    }

    fn detach(&mut self) {
        if let Some(pid) = self.pid {
            tracing::info!("[OVERLAY] detached from process pid={pid}");
        }
        self.pid = None;
        self.process = None;
        self.process_name = None;
        self.window = None;
        self.next_process = None;
        self.next_window = None;
        self.wait_reason = None;
        self.focus = WindowFocus::Inactive;
    }

    fn log_wait(&mut self, reason: WaitReason) {
        if self.wait_reason == Some(reason) {
            return;
        }
        self.wait_reason = Some(reason);
        match reason {
            WaitReason::NoSocketOwner => {
                tracing::info!(
                    "[OVERLAY] waiting: no established TCP owner found for tracked connection"
                );
            }
            WaitReason::NoWindow(pid) => {
                tracing::info!(
                    "[OVERLAY] waiting: no visible top-level window for pid={pid} ({})",
                    self.process_name.as_deref().unwrap_or("unknown")
                );
            }
        }
    }

    fn fail(&mut self, error: String) {
        if self.last_error.as_deref() != Some(error.as_str()) {
            tracing::warn!("[OVERLAY] {error}");
            self.last_error = Some(error);
        }
        self.focus = WindowFocus::Inactive;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polls_reuse_cached_visibility_until_the_native_check_is_due() {
        let mut game = GameWindow {
            focus: WindowFocus::Game,
            next_poll: Some(Instant::now() + Duration::from_secs(60)),
            ..Default::default()
        };
        let deadline = game.next_poll;
        let poll = game.poll(None);
        assert!(poll.attached);
        assert!(!poll.entered_game);
        assert_eq!(game.next_poll, deadline);
        let before = Instant::now();
        game.next_poll = Some(before - POLL_INTERVAL);
        assert!(!game.poll(None).attached);
        assert!(game.next_poll.unwrap() >= before + POLL_INTERVAL);
    }

    #[test]
    fn unbound_polls_preserve_process_retry_deadline() {
        let mut game = GameWindow::default();
        assert!(due(&mut game.next_process));
        let deadline = game.next_process;
        let connection =
            ConnectionKey::new([127, 0, 0, 1].into(), 50_000, [127, 0, 0, 2].into(), 2050);
        for connection in [None, Some(connection), None] {
            assert!(!game.poll(connection).attached);
            assert_eq!(game.next_process, deadline);
        }
        assert!(!due(&mut game.next_process));
        game.next_process = Some(Instant::now() - LOOKUP_INTERVAL);
        assert!(due(&mut game.next_process));
    }

    #[test]
    fn unresolved_attachment_hides_a_previously_visible_overlay() {
        let mut game = GameWindow {
            focus: WindowFocus::Game,
            ..Default::default()
        };
        assert!(!game.poll(None).attached);
        assert!(!game.focus.is_active());
        assert!(game.pid.is_none());
        assert!(game.window.is_none());
    }

    #[test]
    fn missing_window_retries_without_detaching_the_live_process() {
        let pid = std::process::id();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut game = GameWindow {
            pid: Some(pid),
            process: Some(Process::open(pid).unwrap()),
            next_window: Some(deadline),
            focus: WindowFocus::Game,
            ..Default::default()
        };
        assert!(!game.poll(None).attached);
        assert_eq!(game.next_window, Some(deadline));
        assert_eq!(game.pid, Some(pid));
        let before = Instant::now();
        game.next_window = Some(before - LOOKUP_INTERVAL);
        game.next_poll = None;
        assert!(!game.poll(None).attached);
        assert_eq!(game.pid, Some(pid));
        assert!(game.process.is_some());
        assert!(game.window.is_none());
        assert!(game.next_window.unwrap() >= before + LOOKUP_INTERVAL);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a native Windows desktop"]
    fn disappeared_window_is_replaced_without_changing_the_linked_process() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_POPUP, WS_VISIBLE,
        };

        struct Window(isize);
        impl Drop for Window {
            fn drop(&mut self) {
                // SAFETY: this test owns the native window.
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }
        fn create_window() -> Window {
            let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: the class string is valid for the call; the owned window
            // is placed off-screen and must not activate.
            let handle = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    class.as_ptr(),
                    std::ptr::null(),
                    WS_POPUP | WS_VISIBLE,
                    -10_000,
                    -10_000,
                    1,
                    1,
                    0,
                    0,
                    0,
                    std::ptr::null(),
                )
            };
            assert_ne!(handle, 0, "{}", std::io::Error::last_os_error());
            Window(handle)
        }

        let first = create_window();
        let pid = std::process::id();
        let mut game = GameWindow {
            pid: Some(pid),
            process: Some(Process::open(pid).unwrap()),
            window: Some(first.0),
            focus: WindowFocus::Game,
            ..Default::default()
        };
        drop(first);
        assert!(!game.poll(None).attached);
        assert_eq!(game.pid, Some(pid));
        assert!(game.window.is_none());
        assert!(game.next_window.is_none());
        let replacement = create_window();
        game.next_poll = None;
        game.poll(None);
        assert_eq!(game.pid, Some(pid));
        assert_eq!(game.window, Some(replacement.0));
        let title = format!("RealmHound preparation regression {}", pid);
        assert!(!platform::promote(&title));
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: this test owns the window and the title buffer is NUL-terminated.
        assert_ne!(
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                    replacement.0,
                    wide.as_ptr(),
                )
            },
            0
        );
        assert!(platform::promote(&title));
        drop(replacement);
        assert!(!platform::promote(&title));
        platform::dismiss_stale(&title, "");
    }

    #[test]
    fn inspection_failure_hides_without_forgetting_attachment() {
        let mut game = GameWindow {
            pid: Some(123),
            window: Some(456),
            focus: WindowFocus::Game,
            ..Default::default()
        };
        game.fail("inspection unavailable".to_string());
        assert!(!game.focus.is_active());
        assert_eq!(game.pid, Some(123));
        assert_eq!(game.window, Some(456));
        game.detach();
        assert_eq!(game.pid, None);
        assert_eq!(game.window, None);
        assert!(!game.focus.is_active());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_process_stays_linked_across_socket_changes() {
        let pid = std::process::id();
        let mut game = GameWindow {
            pid: Some(pid),
            process: Some(Process::open(pid).unwrap()),
            next_window: Some(Instant::now() + LOOKUP_INTERVAL),
            ..Default::default()
        };
        for port in [None, Some(50_000), Some(50_001)] {
            let connection = port.map(|port| {
                ConnectionKey::new([127, 0, 0, 1].into(), port, [127, 0, 0, 2].into(), 2050)
            });
            assert!(!game.poll(connection).attached);
            assert_eq!(game.pid, Some(pid));
            assert!(game.process.is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exited_process_clears_the_sticky_link() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut game = GameWindow {
            pid: Some(pid),
            process: Some(Process::open(pid).unwrap()),
            next_window: Some(Instant::now() + LOOKUP_INTERVAL),
            ..Default::default()
        };
        assert!(!game.poll(None).attached);
        assert_eq!(game.pid, Some(pid));
        drop(child.stdin.take());
        child.wait().unwrap();
        game.next_poll = None;
        assert!(!game.poll(None).attached);
        assert_eq!(game.pid, None);
        assert!(game.process.is_none());
    }
}

fn due(next: &mut Option<Instant>) -> bool {
    if next.is_some_and(|at| at > Instant::now()) {
        return false;
    }
    *next = Some(Instant::now() + LOOKUP_INTERVAL);
    true
}
