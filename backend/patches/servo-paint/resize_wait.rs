/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Tracks a resize that is waiting for content laid out at the new viewport size.
//!
//! While a [`ResizeWait`] is active on the [`Painter`](crate::painter::Painter), `Resize` and
//! `NewWebRenderFrame` repaint reasons are suppressed so the embedder is not told a frame is
//! ready until WebRender presents a frame built from a display list at the new surface size.

use std::time::{Duration, Instant};

use euclid::{Scale, Size2D};
use style_traits::CSSPixel;
use webrender_api::units::DevicePixel;

/// Safety valve: never wait longer than this for a reflow that may never come.
pub(crate) const MAX_WAIT: Duration = Duration::from_millis(250);
/// Device-pixel tolerance when comparing the layout viewport size to the surface size.
const SIZE_TOLERANCE: f32 = 1.0;

/// Bit positions matching `crate::paint::RepaintReason`.
pub(crate) const REASON_READY_FOR_SCREENSHOT: u8 = 1 << 0;
pub(crate) const REASON_CHANGED_ANIMATION_STATE: u8 = 1 << 1;
pub(crate) const REASON_NEW_WEBRENDER_FRAME: u8 = 1 << 2;
pub(crate) const REASON_RESIZE: u8 = 1 << 3;
pub(crate) const REASON_STARTED_FLINGING: u8 = 1 << 4;
pub(crate) const REASON_BLINKING_CARET: u8 = 1 << 5;
pub(crate) const REASON_FRAME_START: u8 = 1 << 6;

const SUPPRESSED_WHILE_WAITING: u8 = REASON_RESIZE | REASON_NEW_WEBRENDER_FRAME;
// A screenshot waits too: it must not call the old content ready.
const DEFERRED_WHILE_WAITING: u8 =
    REASON_FRAME_START | REASON_STARTED_FLINGING | REASON_READY_FOR_SCREENSHOT;

/// State for a resize whose new-size content has not been presented yet.
pub(crate) struct ResizeWait {
    /// The device-pixel surface size the content must be laid out for.
    pub(crate) target_size: Size2D<u32, DevicePixel>,
    pub(crate) started_at: Instant,
    /// True once the root pipeline display list matching `target_size` has been sent.
    pub(crate) matching_dl_sent: bool,
    /// Frames requested via `generate_frame` before the matching display list transaction was
    /// sent. WebRender processes transactions in order, so this many `NewWebRenderFrameReady`
    /// notifications must be ignored before a frame can be trusted to include the new content.
    pub(crate) stale_frames: usize,
}

/// Whether a display list laid out at `viewport_size` * `hidpi_scale_factor` is laid out for
/// `target_size` device pixels (within [`SIZE_TOLERANCE`]).
pub(crate) fn device_size_matches(
    viewport_size: Size2D<f32, CSSPixel>,
    hidpi_scale_factor: Scale<f32, CSSPixel, DevicePixel>,
    target_size: Size2D<u32, DevicePixel>,
) -> bool {
    let device_size = viewport_size * hidpi_scale_factor.get();
    (device_size.width - target_size.width as f32).abs() <= SIZE_TOLERANCE &&
        (device_size.height - target_size.height as f32).abs() <= SIZE_TOLERANCE
}

impl ResizeWait {
    pub(crate) fn new(target_size: Size2D<u32, DevicePixel>, stale_frames: usize) -> Self {
        Self {
            target_size,
            started_at: Instant::now(),
            matching_dl_sent: false,
            stale_frames,
        }
    }

    pub(crate) fn expired_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) > MAX_WAIT
    }

    pub(crate) fn expired(&self) -> bool {
        self.expired_at(Instant::now())
    }

    /// Record a root pipeline display list transaction. Returns `true` when this is the first
    /// display list laid out for the awaited size; later matching display lists must not reset
    /// `stale_frames`.
    pub(crate) fn on_display_list(
        &mut self,
        viewport_size: Size2D<f32, CSSPixel>,
        hidpi_scale_factor: Scale<f32, CSSPixel, DevicePixel>,
        pending_frames: usize,
    ) -> bool {
        if self.matching_dl_sent {
            return false;
        }
        if !device_size_matches(viewport_size, hidpi_scale_factor, self.target_size) {
            return false;
        }
        self.matching_dl_sent = true;
        self.stale_frames = pending_frames;
        true
    }

    /// Record a `NewWebRenderFrameReady` notification. Returns `true` once a non-stale frame
    /// built after the matching display list has arrived and the resize wait can finish.
    pub(crate) fn on_frame_ready(&mut self) -> bool {
        if !self.matching_dl_sent {
            return false;
        }
        if self.stale_frames > 0 {
            self.stale_frames -= 1;
            false
        } else {
            true
        }
    }
}

/// Outcome of checking whether an active resize wait has expired.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpireOutcome {
    pub(crate) expired: bool,
    pub(crate) visible_reasons: u8,
}

/// Pure state machine coordinating resize-frame gating and deferred animation reasons.
#[derive(Default)]
pub(crate) struct ResizeGate {
    active: Option<ResizeWait>,
    visible_reasons: u8,
    deferred_reasons: u8,
}

impl ResizeGate {
    pub(crate) fn is_waiting(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn visible_bits(&self) -> u8 {
        self.visible_reasons
    }

    /// Start a resize wait, deferring reasons that must not bypass it.
    /// Returns true when the caller should schedule the timeout wake.
    pub(crate) fn enter(
        &mut self,
        target_size: Size2D<u32, DevicePixel>,
        pending_frames: usize,
    ) -> bool {
        self.active = Some(ResizeWait::new(target_size, pending_frames));
        self.deferred_reasons |= self.visible_reasons & DEFERRED_WHILE_WAITING;
        self.visible_reasons &= !(DEFERRED_WHILE_WAITING | SUPPRESSED_WHILE_WAITING);
        true
    }

    pub(crate) fn insert_reason(&mut self, reason_bits: u8) {
        self.visible_reasons |= reason_bits;
        if self.active.is_some() {
            self.deferred_reasons |= self.visible_reasons & DEFERRED_WHILE_WAITING;
            self.visible_reasons &= !(DEFERRED_WHILE_WAITING | SUPPRESSED_WHILE_WAITING);
        }
    }

    /// Reconcile bits written directly to the `Cell<RepaintReason>`.
    pub(crate) fn sanitize_raw_bits(&mut self, raw_bits: u8) {
        self.visible_reasons = raw_bits;
        if self.active.is_some() {
            self.deferred_reasons |= self.visible_reasons & DEFERRED_WHILE_WAITING;
            self.visible_reasons &= !(DEFERRED_WHILE_WAITING | SUPPRESSED_WHILE_WAITING);
        }
    }

    pub(crate) fn has_actionable_repaint(&self) -> bool {
        self.visible_reasons != 0
    }

    pub(crate) fn on_display_list(
        &mut self,
        viewport_size: Size2D<f32, CSSPixel>,
        hidpi_scale_factor: Scale<f32, CSSPixel, DevicePixel>,
        pending_frames: usize,
    ) -> bool {
        if let Some(wait) = self.active.as_mut() {
            wait.on_display_list(viewport_size, hidpi_scale_factor, pending_frames)
        } else {
            false
        }
    }

    pub(crate) fn on_frame_ready(&mut self) -> Option<u8> {
        if self.active.as_mut().is_some_and(ResizeWait::on_frame_ready) {
            self.active = None;
            let restored = self.deferred_reasons;
            self.deferred_reasons = 0;
            self.visible_reasons |= restored;
            Some(restored)
        } else {
            None
        }
    }

    pub(crate) fn maybe_expire_at(&mut self, now: Instant) -> ExpireOutcome {
        if self
            .active
            .as_ref()
            .is_some_and(|wait| wait.expired_at(now))
        {
            self.active = None;
            let restored = self.deferred_reasons;
            self.deferred_reasons = 0;
            self.visible_reasons |= restored | REASON_RESIZE;
            ExpireOutcome {
                expired: true,
                visible_reasons: self.visible_reasons,
            }
        } else {
            ExpireOutcome {
                expired: false,
                visible_reasons: self.visible_reasons,
            }
        }
    }

    pub(crate) fn on_host_render(&mut self) -> bool {
        if self.active.take().is_some() {
            self.deferred_reasons = 0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: f32, h: f32) -> Size2D<f32, CSSPixel> {
        Size2D::new(w, h)
    }

    fn target(w: u32, h: u32) -> Size2D<u32, DevicePixel> {
        Size2D::new(w, h)
    }

    #[test]
    fn exact_match_at_hidpi_one() {
        assert!(device_size_matches(size(800., 600.), Scale::new(1.), target(800, 600)));
    }

    #[test]
    fn exact_match_at_hidpi_two() {
        assert!(device_size_matches(size(400., 300.), Scale::new(2.), target(800, 600)));
    }

    #[test]
    fn fractional_viewport_rounds_within_tolerance() {
        assert!(device_size_matches(size(400.5, 300.25), Scale::new(2.), target(801, 601)));
        assert!(device_size_matches(size(399.75, 299.5), Scale::new(2.), target(799, 599)));
    }

    #[test]
    fn mismatch_rejected() {
        assert!(!device_size_matches(size(800., 600.), Scale::new(1.), target(803, 600)));
        assert!(!device_size_matches(size(800., 600.), Scale::new(1.), target(800, 598)));
        assert!(!device_size_matches(size(800., 600.), Scale::new(2.), target(800, 600)));
    }

    #[test]
    fn stale_frame_gate_requires_matching_dl_then_one_fresh_ready() {
        // Simulates: 2 frames in flight, matching DL sent, then readies arrive.
        let mut wait = ResizeWait::new(target(800, 600), 2);
        assert!(!wait.matching_dl_sent);
        assert!(wait.on_display_list(size(800., 600.), Scale::new(1.), 2));
        assert!(wait.matching_dl_sent);
        assert_eq!(wait.stale_frames, 2);
        // First two readies are for pre-DL frames.
        assert!(!wait.on_frame_ready());
        assert_eq!(wait.stale_frames, 1);
        assert!(!wait.on_frame_ready());
        assert_eq!(wait.stale_frames, 0);
        // The next ready is fresh.
        assert!(wait.on_frame_ready());
        // Without a matching DL the gate never opens even when stale frames drain.
        let mut wait = ResizeWait::new(target(800, 600), 1);
        assert!(!wait.on_frame_ready());
        assert!(!wait.matching_dl_sent);
    }

    #[test]
    fn second_matching_display_list_does_not_reset_stale_frames() {
        let mut wait = ResizeWait::new(target(800, 600), 1);
        assert!(wait.on_display_list(size(800., 600.), Scale::new(1.), 2));
        assert!(wait.matching_dl_sent);
        assert_eq!(wait.stale_frames, 2);

        // A second matching display list must not reset stale_frames.
        assert!(!wait.on_display_list(size(800., 600.), Scale::new(1.), 3));
        assert_eq!(wait.stale_frames, 2);

        // Two stale frames, then the first fresh frame opens the gate.
        assert!(!wait.on_frame_ready());
        assert!(!wait.on_frame_ready());
        assert!(wait.on_frame_ready());
    }

    #[test]
    fn non_matching_display_list_does_not_open_gate() {
        let mut wait = ResizeWait::new(target(800, 600), 0);
        assert!(!wait.on_display_list(size(400., 300.), Scale::new(1.), 1));
        assert!(!wait.matching_dl_sent);
        assert!(!wait.on_frame_ready());
    }

    #[test]
    fn mismatched_size_does_not_match_and_matching_still_works() {
        let mut wait = ResizeWait::new(target(800, 600), 0);
        assert!(!wait.on_display_list(size(400., 300.), Scale::new(1.), 1));
        assert!(wait.on_display_list(size(800., 600.), Scale::new(1.), 0));
        assert!(wait.on_frame_ready());
    }

    #[test]
    fn expiry_is_time_based() {
        let wait = ResizeWait::new(target(800, 600), 0);
        assert!(!wait.expired());
    }

    #[test]
    fn frame_start_and_started_flinging_cannot_bypass_active_resize_wait() {
        let mut gate = ResizeGate::default();
        assert!(gate.enter(target(800, 600), 0));
        assert!(gate.is_waiting());

        gate.insert_reason(REASON_FRAME_START);
        assert!(!gate.has_actionable_repaint());
        gate.insert_reason(REASON_STARTED_FLINGING);
        assert!(!gate.has_actionable_repaint());
        gate.insert_reason(REASON_NEW_WEBRENDER_FRAME);
        assert!(!gate.has_actionable_repaint());

        assert!(gate.on_display_list(size(800., 600.), Scale::new(1.), 0));
        assert_eq!(
            gate.on_frame_ready(),
            Some(REASON_FRAME_START | REASON_STARTED_FLINGING)
        );
        assert!(!gate.is_waiting());
        assert!(gate.has_actionable_repaint());
        assert_eq!(
            gate.visible_bits(),
            REASON_FRAME_START | REASON_STARTED_FLINGING
        );
    }

    #[test]
    fn direct_cell_write_of_started_flinging_is_sanitized_during_wait() {
        let mut gate = ResizeGate::default();
        assert!(gate.enter(target(800, 600), 0));
        // Simulates a direct write into the repaint reason cell during the wait.
        gate.sanitize_raw_bits(REASON_STARTED_FLINGING | REASON_FRAME_START);
        assert!(!gate.has_actionable_repaint());
        assert_eq!(gate.visible_bits(), 0);

        assert!(gate.on_display_list(size(800., 600.), Scale::new(1.), 0));
        assert_eq!(
            gate.on_frame_ready(),
            Some(REASON_STARTED_FLINGING | REASON_FRAME_START)
        );
        assert!(gate.has_actionable_repaint());
        assert_eq!(
            gate.visible_bits(),
            REASON_STARTED_FLINGING | REASON_FRAME_START
        );
    }

    #[test]
    fn expiry_restores_deferred_reasons_and_requests_resize() {
        let mut gate = ResizeGate::default();
        assert!(gate.enter(target(800, 600), 1));
        gate.insert_reason(REASON_FRAME_START | REASON_STARTED_FLINGING);
        assert!(!gate.maybe_expire_at(Instant::now()).expired);

        if let Some(wait) = gate.active.as_mut() {
            wait.started_at = Instant::now() - MAX_WAIT - Duration::from_millis(10);
        }

        let outcome = gate.maybe_expire_at(Instant::now());
        assert!(outcome.expired);
        assert_eq!(
            outcome.visible_reasons,
            REASON_FRAME_START | REASON_STARTED_FLINGING | REASON_RESIZE
        );
        assert!(!gate.is_waiting());
    }

    #[test]
    fn host_render_cancels_active_wait_and_clears_deferred_reasons() {
        let mut gate = ResizeGate::default();
        assert!(gate.enter(target(800, 600), 1));
        gate.insert_reason(REASON_FRAME_START);
        assert!(gate.on_host_render());
        assert!(!gate.is_waiting());
        assert!(!gate.on_host_render());

        // The wait is cancelled, so new reasons act immediately.
        gate.insert_reason(REASON_STARTED_FLINGING);
        assert!(gate.has_actionable_repaint());
    }
}
