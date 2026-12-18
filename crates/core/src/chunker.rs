/// Bounded round-robin frame dispatcher with sliding-window backpressure.
///
/// Guarantees that at most `window_size` frames are ever in flight between tab assignment
/// (`next_assign`) and ordered encoder completion (`next_encode`), bounding reorder buffer
/// memory regardless of slow-tab skew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameDispatcher {
    pub total_frames: u32,
    pub window_size: usize,
    pub next_assign: u32,
    pub next_encode: u32,
}

impl FrameDispatcher {
    /// Creates a dispatcher with `window_size = workers.max(1) * 2`.
    pub fn new(total_frames: u32, workers: usize) -> Self {
        Self::with_window(total_frames, workers.max(1).saturating_mul(2))
    }

    /// Creates a dispatcher with an explicit sliding-window bound (`>= 1`).
    pub fn with_window(total_frames: u32, window_size: usize) -> Self {
        Self {
            total_frames,
            window_size: window_size.max(1),
            next_assign: 0,
            next_encode: 0,
        }
    }

    /// Returns the next frame index to assign iff frames remain AND the in-flight window has room.
    pub fn next_frame_if_allowed(&mut self) -> Option<u32> {
        let limit = (self.next_encode as u64).saturating_add(self.window_size as u64);
        if self.next_assign < self.total_frames && (self.next_assign as u64) < limit {
            let frame = self.next_assign;
            self.next_assign += 1;
            Some(frame)
        } else {
            None
        }
    }

    /// Marks the oldest ordered frame as encoded, advancing `next_encode` and unlocking backpressure.
    pub fn mark_encoded(&mut self) {
        if self.next_encode < self.total_frames {
            self.next_encode += 1;
        }
    }

    pub fn is_complete(&self) -> bool {
        self.next_encode >= self.total_frames
    }

    pub fn in_flight(&self) -> u32 {
        self.next_assign.saturating_sub(self.next_encode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatcher_enforces_window_saturation_and_unlocks_on_encode() {
        let mut d = FrameDispatcher::new(10, 2); // window_size = 4
        assert_eq!(d.window_size, 4);
        assert_eq!(d.next_frame_if_allowed(), Some(0));
        assert_eq!(d.next_frame_if_allowed(), Some(1));
        assert_eq!(d.next_frame_if_allowed(), Some(2));
        assert_eq!(d.next_frame_if_allowed(), Some(3));
        // Window is now saturated (4 in flight).
        assert_eq!(d.next_frame_if_allowed(), None);
        assert_eq!(d.in_flight(), 4);

        d.mark_encoded();
        assert_eq!(d.next_encode, 1);
        assert_eq!(d.next_frame_if_allowed(), Some(4));
        assert_eq!(d.next_frame_if_allowed(), None);
    }

    #[test]
    fn dispatcher_handles_zero_frames() {
        let mut d = FrameDispatcher::new(0, 4);
        assert!(d.is_complete());
        assert_eq!(d.next_frame_if_allowed(), None);
    }
}
