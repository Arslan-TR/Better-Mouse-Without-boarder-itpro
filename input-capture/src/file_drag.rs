//! Files that are dragged over the edge of the screen (Windows only).
//!
//! The drag belongs to the program it was started in and can not leave this
//! computer. While the pointer crosses the edge with the left button down, a
//! small invisible window is put below it. If files are dragged, it learns
//! their names, then the local drag is cancelled. The files themselves are not
//! touched. From then on only the button is watched: releasing it on the other
//! computer drops the files there.

use std::path::PathBuf;
use std::sync::OnceLock;

use tokio::sync::mpsc::UnboundedSender;

use crate::Position;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDrag {
    /// the pointer left the screen at `pos` with these files
    Files {
        id: u32,
        pos: Position,
        paths: Vec<PathBuf>,
        /// The button was pressed by a program, like the one that emulates the
        /// input of another device, and not with a mouse of this one.
        emulated: bool,
    },
    /// The button was released while the input was captured. Can arrive before
    /// `Files`, and also if no files are dragged at all.
    Released { id: u32 },
    /// The capture ended, because the pointer came back or returned to the
    /// device that controls it. Can arrive before `Files` as well.
    Cancelled { id: u32 },
    /// the user pressed escape
    Escaped { id: u32 },
}

static SINK: OnceLock<UnboundedSender<FileDrag>> = OnceLock::new();

/// Report dragged files to `sink`. Without a call to this
/// function drags are left alone.
pub fn enable(sink: UnboundedSender<FileDrag>) {
    if SINK.set(sink).is_err() {
        log::warn!("file drags are already reported to someone else");
    }
}

#[cfg(windows)]
pub(crate) fn enabled() -> bool {
    SINK.get().is_some()
}

#[cfg(windows)]
pub(crate) fn report(event: FileDrag) {
    if let Some(sink) = SINK.get() {
        let _ = sink.send(event);
    }
}

/// Whether it is still being found out what is dragged. Until then the left
/// button must stay down: releasing it could drop the files at the edge.
pub fn is_identifying() -> bool {
    #[cfg(windows)]
    return crate::windows::drop_window::is_identifying();
    #[cfg(not(windows))]
    false
}
