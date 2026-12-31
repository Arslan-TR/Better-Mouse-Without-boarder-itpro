//! Decides when files that are dragged over the edge of the screen are sent,
//! and to whom.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use input_capture::Position;
use input_capture::file_drag::FileDrag;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recipient {
    /// the device this one sends its input to at this edge
    ClientAt(Position),
    /// the device that controlled the pointer until it crossed the edge
    Controller(SocketAddr),
}

/// The drag that is going on, its events can arrive in any order.
///
/// Files are only sent if it is known who dragged them where:
/// - The pointer belongs to this device: they are sent to the device at that
///   edge, once the button is released there.
/// - The pointer is controlled by another device and returns to it: this device
///   does not get to know when the button is released, so they are sent right
///   away, but only to the device that controlled the pointer.
struct Files {
    pos: Position,
    paths: Vec<PathBuf>,
    emulated: bool,
    at: Instant,
}

/// Longer than it takes to find out which files are dragged. What is further
/// apart does not belong to the same crossing of the edge.
const SAME_CROSSING: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct DragTracker {
    id: Option<u32>,
    files: Option<Files>,
    /// whether the button was released (or else the drag cancelled)
    released: Option<bool>,
    controller: Option<(SocketAddr, Instant)>,
    /// nobody gets the files of this drag, whatever happens next
    discarded: bool,
    /// when it was unclear whose drag it is
    ambiguous: Option<Instant>,
}

impl DragTracker {
    pub(crate) fn handle(&mut self, event: FileDrag) -> Option<(Recipient, Vec<PathBuf>)> {
        let (FileDrag::Files { id, .. }
        | FileDrag::Released { id }
        | FileDrag::Cancelled { id }
        | FileDrag::Escaped { id }) = event;
        if self.id != Some(id) {
            self.id = Some(id);
            self.files = None;
            self.released = None;
            // may be the first that is heard of an ambiguous drag
            let ambiguous = self.ambiguous.take();
            self.discarded = ambiguous.is_some_and(|at| at.elapsed() < SAME_CROSSING);
        }
        match event {
            FileDrag::Files {
                pos,
                paths,
                emulated,
                ..
            } => {
                self.files = Some(Files {
                    pos,
                    paths,
                    emulated,
                    at: Instant::now(),
                })
            }
            FileDrag::Released { .. } => {
                self.released.get_or_insert(true);
            }
            FileDrag::Cancelled { .. } => {
                self.released.get_or_insert(false);
            }
            FileDrag::Escaped { .. } => {
                self.discarded = true;
            }
        }
        self.decide()
    }

    /// The pointer crossed an edge, it is not yet known whose it was.
    /// Called once for every device at that edge.
    pub(crate) fn crossing(&mut self) {
        /// it takes longer to come back and cross the edge again
        const REPEATED: Duration = Duration::from_millis(200);
        self.controller.take_if(|(_, at)| at.elapsed() > REPEATED);
    }

    /// The pointer returned to the device that controlled it.
    pub(crate) fn returned_to(
        &mut self,
        controller: SocketAddr,
    ) -> Option<(Recipient, Vec<PathBuf>)> {
        self.controller = Some((controller, Instant::now()));
        self.decide()
    }

    /// Several devices hold the button down: nobody gets the files.
    pub(crate) fn discard(&mut self) {
        self.controller = None;
        self.files = None;
        self.discarded = true;
        self.ambiguous = Some(Instant::now());
    }

    fn decide(&mut self) -> Option<(Recipient, Vec<PathBuf>)> {
        if self.discarded {
            self.files = None;
        }
        let files = self.files.as_ref()?;
        let controller = self
            .controller
            // someone may use the mouse of this device at the same time
            .filter(|_| files.emulated && files.at.elapsed() < SAME_CROSSING)
            .filter(|(_, at)| at.elapsed() < SAME_CROSSING);
        let recipient = match (controller, self.released) {
            // the button is also released here then, that is not a drop
            (Some((addr, _)), _) => Recipient::Controller(addr),
            (None, Some(true)) => Recipient::ClientAt(files.pos),
            _ => return None,
        };
        self.controller = None;
        self.files.take().map(|files| (recipient, files.paths))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASED: FileDrag = FileDrag::Released { id: 1 };
    const CANCELLED: FileDrag = FileDrag::Cancelled { id: 1 };
    const CLIENT: Recipient = Recipient::ClientAt(Position::Right);

    fn files(id: u32) -> FileDrag {
        files_dragged(id, true)
    }

    fn files_dragged(id: u32, emulated: bool) -> FileDrag {
        FileDrag::Files {
            id,
            emulated,
            pos: Position::Right,
            paths: vec!["a".into()],
        }
    }

    fn controller() -> SocketAddr {
        "10.0.0.2:5000".parse().unwrap()
    }

    fn recipients(events: &[FileDrag]) -> Vec<Recipient> {
        let mut tracker = DragTracker::default();
        let events = events.iter().cloned();
        events
            .filter_map(|e| tracker.handle(e).map(|(r, _)| r))
            .collect()
    }

    #[test]
    fn sent_once_when_released_on_the_other_device() {
        assert_eq!(recipients(&[files(1)]), []);
        assert_eq!(recipients(&[files(1), RELEASED]), [CLIENT]);
        // released before it was known what is dragged
        assert_eq!(recipients(&[RELEASED, files(1)]), [CLIENT]);
        assert_eq!(recipients(&[RELEASED, files(1), RELEASED]), [CLIENT]);
    }

    #[test]
    fn not_sent_when_cancelled() {
        assert_eq!(recipients(&[files(1), CANCELLED]), []);
        assert_eq!(recipients(&[CANCELLED, files(1)]), []);
        assert_eq!(recipients(&[files(1), CANCELLED, RELEASED]), []);
    }

    #[test]
    fn events_of_another_drag_do_not_count() {
        assert_eq!(recipients(&[RELEASED, files(2)]), []);
        assert_eq!(recipients(&[files(1), FileDrag::Released { id: 2 }]), []);
    }

    #[test]
    fn returning_pointer_takes_the_files_to_its_device_only() {
        let expected = Some((Recipient::Controller(controller()), vec!["a".into()]));
        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.handle(files(1)), None);
        assert_eq!(t.handle(CANCELLED), None);
        assert_eq!(t.returned_to(controller()), expected);
        // releasing the button here afterwards must not send them to the client
        assert_eq!(t.handle(RELEASED), None);

        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.returned_to(controller()), None);
        assert_eq!(t.handle(files(1)), expected);
    }

    #[test]
    fn local_mouse_does_not_send_to_the_device_that_returns_meanwhile() {
        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.returned_to(controller()), None);
        assert_eq!(t.handle(files_dragged(1, false)), None);
        assert_eq!(t.handle(CANCELLED), None);
        assert_eq!(t.returned_to(controller()), None);
    }

    #[test]
    fn cancelled_drag_is_not_sent_when_the_pointer_returns_later() {
        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.handle(files(1)), None);
        assert_eq!(t.handle(CANCELLED), None);
        t.files.as_mut().unwrap().at = Instant::now().checked_sub(2 * SAME_CROSSING).unwrap();
        t.crossing();
        assert_eq!(t.returned_to(controller()), None);
    }

    #[test]
    fn escape_discards_the_files() {
        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.handle(files(1)), None);
        assert_eq!(t.handle(FileDrag::Escaped { id: 1 }), None);
        assert_eq!(t.returned_to(controller()), None);
        assert_eq!(t.handle(RELEASED), None);
    }

    #[test]
    fn ambiguous_drag_is_not_sent() {
        // the button is released here afterwards, that is not a drop
        let mut t = DragTracker::default();
        t.crossing();
        assert_eq!(t.handle(files(1)), None);
        t.discard();
        assert_eq!(t.handle(RELEASED), None);

        let mut t = DragTracker::default();
        t.crossing();
        t.discard();
        assert_eq!(t.handle(files(1)), None);
        assert_eq!(t.handle(RELEASED), None);
        assert_eq!(t.returned_to(controller()), None);
        t.controller = None;
        // the next one is not affected
        assert_eq!(t.handle(files(2)), None);
        let next = t.handle(FileDrag::Released { id: 2 }).map(|(r, _)| r);
        assert_eq!(next, Some(CLIENT));
    }

    #[test]
    fn several_devices_at_the_same_edge() {
        let mut t = DragTracker::default();
        t.crossing();
        t.returned_to(controller());
        t.crossing();
        let recipient = t.handle(files(1)).map(|(r, _)| r);
        assert_eq!(recipient, Some(Recipient::Controller(controller())));
    }

    #[test]
    fn local_pointer_does_not_send_to_an_earlier_controller() {
        let mut t = DragTracker::default();
        t.returned_to(controller());
        let earlier = Instant::now().checked_sub(Duration::from_millis(500));
        t.controller = earlier.map(|at| (controller(), at));
        // the next crossing is made with the mouse of this device
        t.crossing();
        assert_eq!(t.handle(files(1)), None);
        assert_eq!(t.handle(CANCELLED), None);
    }
}
