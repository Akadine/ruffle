//! Custom event type for desktop ruffle

use ruffle_core::events::PlayerEvent;
use ruffle_core::events::PlayerNotification;
use ruffle_core::player_state::PlayerStateArchive;
use ruffle_frontend_utils::content::ContentDescriptor;

use crate::gui::DialogDescriptor;
use crate::player::{LaunchOptions, PlayerRunnable};

pub enum OpenType {
    File,
    Directory,
}

/// User-defined events.
pub enum RuffleEvent {
    /// Input and inspection requests from the opt-in stdin debug worker.
    DebugWorker(DebugWorkerRequest),
    /// Indicates that a task is ready to be polled.
    TaskPoll(PlayerRunnable),

    /// Indicates that an asynchronous SWF metadata load has been completed.
    OnMetadata(ruffle_core::swf::HeaderExt),

    /// The user requested to pick and then open a file.
    BrowseAndOpen(Box<LaunchOptions>, OpenType),

    /// The user requested to open a movie.
    Open(ContentDescriptor, Box<LaunchOptions>),

    /// The user requested to close the current SWF.
    CloseFile,

    /// The user requested to enter full screen.
    EnterFullScreen,

    /// The user requested to exit full screen.
    ExitFullScreen,

    /// The user requested to exit Ruffle.
    ExitRequested,

    /// The user selected an item in the right-click context menu.
    ContextMenuItemClicked(usize),

    /// The movie wants to open a dialog.
    OpenDialog(DialogDescriptor),

    /// Ruffle core has a notification to handle.
    PlayerNotification(PlayerNotification),

    /// Export Ruffle Bundle from currently playing content and open save dialog.
    ExportBundle,

    /// A save-state archive has been read and validated on a blocking worker.
    StateArchiveLoaded {
        slot: u8,
        swf_sha256: String,
        result: Result<PlayerStateArchive, String>,
    },

    /// A save-state archive has finished writing.
    StateSaveCompleted {
        slot: u8,
        result: Result<(), String>,
    },
}

pub enum DebugWorkerRequest {
    Input {
        id: serde_json::Value,
        event: PlayerEvent,
        native_resolution_coordinates: bool,
    },
    State {
        id: serde_json::Value,
    },
    Focus {
        id: serde_json::Value,
        focused: bool,
    },
    Quit {
        id: serde_json::Value,
    },
}
