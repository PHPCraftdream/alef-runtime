// SPDX-License-Identifier: MIT OR Apache-2.0
//! When the event loop has to wake for a window on its own.
use std::time::{Duration, Instant};

use super::REVEAL_POLL;

/// The next frame of an animation: about 60 frames a second.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// What of one window decides when the loop wakes up on its own.
#[derive(Clone, Copy, Debug)]
pub struct WakeInput {
    /// The page announced an animation frame.
    pub animating: bool,
    /// The window is shown and not minimized: a hidden window gets no redraw.
    pub shown: bool,
    /// When the next animation frame is due.
    pub next_frame: Instant,
    /// The window has been shown for the first time.
    pub revealed: bool,
    /// Deadline of an unanswered close request.
    pub close: Option<Instant>,
}

/// Whether a window is on screen (shown and not minimized), so its animation needs frames.
/// `None` from the system (unknown) counts as shown.
pub fn on_screen(visible: Option<bool>, minimized: Option<bool>) -> bool {
    visible.unwrap_or(true) && !minimized.unwrap_or(false)
}

/// The earliest moment one window needs the loop, if any: the next animation frame of a shown
/// window, the poll for a window not revealed yet, an unanswered close request.
pub fn window_wake(now: Instant, window: WakeInput) -> Option<Instant> {
    let animation = (window.animating && window.shown).then_some(window.next_frame);
    let reveal = (!window.revealed).then(|| now + REVEAL_POLL);
    [animation, reveal, window.close]
        .into_iter()
        .flatten()
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_on_screen_only_when_shown_and_not_minimized() {
        assert!(!on_screen(Some(false), Some(false)));
        assert!(!on_screen(Some(true), Some(true)));
        assert!(on_screen(Some(true), Some(false)));
        assert!(on_screen(None, None));
        assert!(!on_screen(None, Some(true)));
        assert!(on_screen(Some(true), None));
    }

    #[test]
    fn a_hidden_window_does_not_wake_for_animation() {
        let now = Instant::now();
        let past = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let hidden = WakeInput {
            animating: true,
            shown: false,
            next_frame: past,
            revealed: true,
            close: None,
        };
        assert_eq!(window_wake(now, hidden), None);
        assert_eq!(
            window_wake(
                now,
                WakeInput {
                    revealed: false,
                    ..hidden
                }
            ),
            Some(now + REVEAL_POLL)
        );
    }

    #[test]
    fn a_shown_window_wakes_for_its_next_animation_frame() {
        let now = Instant::now();
        let due = now + Duration::from_millis(5);
        let shown = WakeInput {
            animating: true,
            shown: true,
            next_frame: due,
            revealed: true,
            close: None,
        };
        assert_eq!(window_wake(now, shown), Some(due));
        assert_eq!(
            window_wake(
                now,
                WakeInput {
                    animating: false,
                    ..shown
                }
            ),
            None
        );
    }

    #[test]
    fn reveal_poll_and_close_deadline_take_the_earliest_time() {
        let now = Instant::now();
        let late = now + Duration::from_secs(30);
        let base = WakeInput {
            animating: true,
            shown: true,
            next_frame: late,
            revealed: false,
            close: None,
        };
        assert_eq!(window_wake(now, base), Some(now + REVEAL_POLL));
        let close = now + Duration::from_millis(10);
        assert_eq!(
            window_wake(
                now,
                WakeInput {
                    close: Some(close),
                    ..base
                }
            ),
            Some(close)
        );
        assert_eq!(
            window_wake(
                now,
                WakeInput {
                    close: Some(late),
                    ..base
                }
            ),
            Some(now + REVEAL_POLL)
        );
    }
}
