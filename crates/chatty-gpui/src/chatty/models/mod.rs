// Re-export everything from chatty-core models (types + submodules)
pub use chatty_core::models::*;
// The conversations store moved to chatty-core's session module (AGE-2895).
pub use chatty_core::session::{ConversationsStore, conversations_store};

// Local gpui-specific modules
pub mod error_notifier;
pub mod stream_manager;

pub use error_notifier::{ErrorNotifier, ErrorNotifierEvent, GlobalErrorNotifier};
pub use stream_manager::{GlobalStreamManager, StreamManager, StreamManagerEvent, StreamStatus};
